//! Sets (idn-extensions.md §E.12.11): named, ordered lists of items in a tree (one parent
//! each), kept in the library's index ([`crate::index::Set`]). No file is copied or moved
//! by being in a set; an item may be in any number. Requests: `sets`, `set_make`,
//! `set_change`, `set_items`, `set_delete`, and for what a set holds beside media items
//! `set_entries`, `set_entry_make`, `set_entry_change`, `set_entry_delete`,
//! `set_folder_make`, `set_folder_change`, `set_folder_delete`, `set_layout`,
//! `set_entry_choose` ([`crate::kinds`]); changes on the feed as `set_changed`, and the
//! sets' events alone, to catch up, from `set_changes`.
//!
//! Where a thing is, and each list's order, carry their own times ([`Set::placed`],
//! [`Set::ordered`], [`SetFolder::changed`]): every call that puts a thing in a list
//! stamps it, every call that gives a list's order stamps that list, so two changes
//! elsewhere merge thing by thing ([`crate::sync`]).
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
//! `rights`, `holder`, `restored`, `deleted`, `entries` (`added` and `changed` as
//! `[{"id", "rev"}]`, `removed`, and `conflicts` and `chosen` when some are), `layout`
//! (`moved`, `ordered`, `folders`, and `replaced` when it replaced a list's order made
//! since its maker saw it). Each names its `set`; one names at most
//! [`MAX_SET_EVENT_IDS`] ids, a bigger change told as several (all but the last with
//! `"more": true`). A set whose child sets changed (one made,
//! moved in or out, reordered, deleted) is told as `order` with its `children`; a set
//! whose items only changed order as `order` with the items' `order`; `items` carries the
//! ids `added` and `removed`; `restored`: given back what a version had
//! ([`crate::merge`]). A change carrying an older `rev` is refused as changed elsewhere
//! (with the set as it is now), unless sent with `"overwrite": true`: the set as it was is
//! kept as a version then.

use crate::index::{
    self, Index, MAX_SET_DEPTH, MAX_SET_ENTRIES_ASKED, MAX_SET_ENTRY_KIND, MAX_SET_ENTRY_NAME,
    MAX_SET_EVENT_IDS, MAX_SET_FOLDER_DEPTH, MAX_SET_FOLDERS, MAX_SET_ITEMS, MAX_SETS, Replaced,
    Rights, Set, SetEntry, SetFolder,
};
use crate::merge::Rev;
use crate::server::{Caller, LibraryServer};
use crate::{Library, kinds};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;

mod answers;
mod client;
mod edits;
mod entries;

use client::*;
pub use client::{Brief, EntryOf, SetCounts};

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
            | kinds::SET_ENTRY_CHOOSE
            | kinds::SET_CHANGES
    ) {
        return None;
    }
    let mut ix = lib.index.lock_ok();
    // (A move the sync doesn't allow, refused before anything changes: a synced top-level
    // set under another set, a set of a synced tree out of it.)
    if kind == kinds::SET_CHANGE
        && has(v, "parent")
        && let Ok(to) = parent_of(v)
        && let Some(id) = v["id"].as_str()
        && ix.may_see_set(who, id)
        && let Err(e) = lib.sync.may_move(&ix, id, to.as_deref())
    {
        return Some(Err(e));
    }
    let r = match kind {
        kinds::SETS => return Some(ix.sets_answer(who, v)),
        kinds::SET_ENTRIES => return Some(ix.set_entries_answer(who, v)),
        kinds::SET_CHANGES => return Some(ix.set_changes_answer(who, v)),
        kinds::SET_ENTRY_CHOOSE => ix.set_entry_choose(who, v),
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
            // (Media items taken out of a synced set: who did it, and whether for every
            // campus, `"everywhere": true`, told to the sync with the index still held,
            // so no pass sees them without it.)
            let set = v["id"].as_str().unwrap_or("");
            let items = |ix: &Index| -> Vec<String> {
                let s = ix.sets.get(set);
                let ids = s.into_iter().flat_map(|s| s.items.iter());
                ids.map(|i| ix.resolve(i).to_owned()).collect()
            };
            let takes = matches!(v["how"].as_str(), Some("remove" | "set"));
            let had = if kind == kinds::SET_ITEMS && takes {
                items(&ix)
            } else {
                Vec::new()
            };
            let r = if kind == kinds::SET_CHANGE {
                ix.set_change(who, v)
            } else {
                ix.set_items(who, v)
            };
            if r.is_ok() && !had.is_empty() {
                let now = items(&ix);
                let out: Vec<String> = had
                    .iter()
                    .filter(|i| !now.contains(i))
                    .map(|i| crate::sync::out_key(set, i))
                    .collect();
                lib.sync
                    .deleted_by(&out, &who.label(), v["everywhere"] == true);
            }
            ix.settle_kept(kept);
            r
        }
        _ => ix.set_delete(who, v),
    };
    // A set, entries or a folder deleted: who did it, and whether for every campus
    // (`"everywhere": true`: sent as a delete that travels, whatever this campus's own
    // do), told to the sync with the index still held, so no pass sees the delete
    // without it.
    if let Ok(done) = &r
        && matches!(
            kind,
            kinds::SET_DELETE | kinds::SET_ENTRY_DELETE | kinds::SET_FOLDER_DELETE
        )
    {
        lib.sync.deleted_by(
            &answer_ids(done, "deleted"),
            &who.label(),
            v["everywhere"] == true,
        );
    }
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
        let id = index::new_id();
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
/// than every time it holds) and `layout_by`. That time, to stamp what changed with.
fn stamp_layout(s: &mut Set, who: &Caller, v: &Value) -> u64 {
    let at = s.time_now();
    s.layout_at = at;
    s.layout_by = layout_by(who, v);
    at
}

/// Stamps what changed in set `s`'s layout since it was `was` ([`Set::stamp_since`]),
/// and when anything did, who changed it (`who` with request `v`).
fn stamp_moves(
    s: &mut Set,
    was: &BTreeMap<String, Vec<String>>,
    who: &Caller,
    v: &Value,
) -> index::Stamped {
    let at = s.time_now();
    let st = s.stamp_since(was, at);
    if st.any {
        s.layout_by = layout_by(who, v);
    }
    st
}

/// Set `s`'s entries, folders and media items in layout order, each folder followed by
/// what it holds, each with the list it is in ("" the top).
fn set_walk_in(s: &Set) -> Vec<(&str, &str)> {
    fn walk<'a>(
        s: &'a Set,
        key: &'a str,
        seen: &mut HashSet<&'a str>,
        out: &mut Vec<(&'a str, &'a str)>,
    ) {
        for id in s.layout.get(key).into_iter().flatten() {
            out.push((id, key));
            if s.folders.contains_key(id) && seen.insert(id) {
                walk(s, id, seen, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(s, "", &mut HashSet::new(), &mut out);
    out
}

/// Lists `fields` (each a field's name and its values) cut into parts of at most
/// [`MAX_SET_EVENT_IDS`] values all together, each part with every field (empty where
/// none is left): what one event tells. One part at least.
fn in_parts(fields: Vec<(&str, Vec<Value>)>) -> Vec<serde_json::Map<String, Value>> {
    let empty: serde_json::Map<String, Value> = fields
        .iter()
        .map(|(k, _)| ((*k).to_owned(), json!([])))
        .collect();
    let (mut parts, mut part, mut n) = (Vec::new(), empty.clone(), 0);
    for (k, values) in fields {
        for x in values {
            if n == MAX_SET_EVENT_IDS {
                parts.push(std::mem::replace(&mut part, empty.clone()));
                n = 0;
            }
            if let Some(Value::Array(a)) = part.get_mut(k) {
                a.push(x);
            }
            n += 1;
        }
    }
    parts.push(part);
    parts
}

/// What a change of a set's layout tells on the feed ([`Index::set_tell_layout`]).
#[derive(Debug, Clone, Default)]
pub(crate) struct LayoutTold {
    /// Things put in another list.
    pub moved: Vec<String>,
    /// Lists whose order was given ("" the top).
    pub ordered: Vec<String>,
    /// Folders made, changed (name or data) and deleted.
    pub folders_added: Vec<String>,
    pub folders_changed: Vec<String>,
    pub folders_removed: Vec<String>,
    /// A list's order given since the caller last saw the layout, that this change
    /// replaced: `{"at", "by", "folder"}`.
    pub replaced: Option<Value>,
}

impl From<index::Stamped> for LayoutTold {
    fn from(st: index::Stamped) -> LayoutTold {
        LayoutTold {
            moved: st.moved,
            ordered: st.ordered,
            ..Default::default()
        }
    }
}

impl LayoutTold {
    /// Whether it tells nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.moved.is_empty()
            && self.ordered.is_empty()
            && self.folders_added.is_empty()
            && self.folders_changed.is_empty()
            && self.folders_removed.is_empty()
            && self.replaced.is_none()
    }
}

/// What set `was` becoming `now` tells of its layout, as the changes made here tell it:
/// the things put in another list, the lists whose order (of the things in them before
/// and now) changed, as [`Set::stamp_since`] finds them, and the folders made, changed
/// (name or data) and deleted. Nothing is stamped (a set taken in from another campus
/// brings its own times).
pub(crate) fn layout_between(was: &Set, now: &Set) -> LayoutTold {
    let list_was: HashMap<&str, &str> = was
        .layout
        .iter()
        .flat_map(|(k, l)| l.iter().map(move |i| (i.as_str(), k.as_str())))
        .collect();
    let mut told = LayoutTold::default();
    for (k, l) in &now.layout {
        for id in l {
            if list_was.get(id.as_str()).is_some_and(|w| *w != k.as_str()) {
                told.moved.push(id.clone());
            }
        }
        if let Some(w) = was.layout.get(k) {
            let in_now: HashSet<&str> = l.iter().map(String::as_str).collect();
            let in_was: HashSet<&str> = w.iter().map(String::as_str).collect();
            let a = w.iter().filter(|i| in_now.contains(i.as_str()));
            let b = l.iter().filter(|i| in_was.contains(i.as_str()));
            if a.ne(b) {
                told.ordered.push(k.clone());
            }
        }
    }
    for (f, n) in &now.folders {
        match was.folders.get(f) {
            None => told.folders_added.push(f.clone()),
            Some(w) if w.name != n.name || w.data != n.data => {
                told.folders_changed.push(f.clone());
            }
            Some(_) => {}
        }
    }
    told.folders_removed = was
        .folders
        .keys()
        .filter(|f| !now.folders.contains_key(*f))
        .cloned()
        .collect();
    told
}

/// Entries of set `s` whose `conflict_of` is one of `ids`: their pairing ended (a
/// change, their `rev` raised). Their ids.
fn end_conflicts(s: &mut Set, ids: &BTreeSet<String>) -> Vec<String> {
    let mut ended = Vec::new();
    for e in s.entries.values_mut() {
        if e.conflict_of.as_ref().is_some_and(|c| ids.contains(c)) {
            e.conflict_of = None;
            e.conflict_by = None;
            e.rev += 1;
            ended.push(e.id.clone());
        }
    }
    ended
}

#[cfg(test)]
mod tests;
