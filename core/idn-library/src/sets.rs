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
    /// in the trash or gone) and the folder it is in; its layout with its media items as
    /// they are now. (Not the times of each thing and list: the sync's.)
    pub(crate) fn set_json(&self, s: &Set) -> Value {
        let mut v = s.to_json();
        if let Some(o) = v.as_object_mut() {
            o.remove("placed");
            o.remove("ordered");
        }
        v["items"] = json!(self.set_items_now(&s.items));
        let walk = set_walk_in(s);
        v["entries"] = json!(
            walk.iter()
                .filter_map(|(x, f)| Some((s.entries.get(*x)?, *f)))
                .map(|(e, f)| self.entry_json_in(e, f))
                .collect::<Vec<_>>()
        );
        v["folders"] = json!(
            walk.iter()
                .filter_map(|(x, _)| s.folders.get(*x))
                .map(|f| self.folder_json(f))
                .collect::<Vec<_>>()
        );
        v["layout"] = self.layout_now(s);
        if let Some(g) = self.far_gone.get(&s.id) {
            v["gone_at"] = g.clone();
        }
        v
    }

    /// Folder `f` as answered: with the campuses that no longer have it, when it stays
    /// here after a delete elsewhere (`"gone_at"`).
    pub(crate) fn folder_json(&self, f: &SetFolder) -> Value {
        let mut v = f.to_json();
        if let Some(g) = self.far_gone.get(&f.id) {
            v["gone_at"] = g.clone();
        }
        v
    }

    /// Set `s` as answered without what it holds (`items`, `entries`, `folders`,
    /// `layout`), made without copying any of that.
    fn set_head_json(&self, s: &Set) -> Value {
        let mut v = json!({"id": s.id, "name": s.name, "parent": s.parent,
            "holder": s.holder, "children": s.children,
            "rights": s.rights.as_ref().map(Rights::to_json), "rev": s.rev,
            "layout_at": s.layout_at});
        if let Some(b) = &s.layout_by {
            v["layout_by"] = b.clone();
        }
        if let Some(g) = self.far_gone.get(&s.id) {
            v["gone_at"] = g.clone();
        }
        v
    }

    /// Set `s` as answered briefly: without what it holds, with how much it holds,
    /// `"counts": {"items", "entries", "folders", "kinds": {KIND: n}}` (its items as they
    /// are now; its entries by kind).
    fn set_brief_json(&self, s: &Set) -> Value {
        let mut kinds: BTreeMap<&str, u64> = BTreeMap::new();
        for e in s.entries.values() {
            *kinds.entry(e.kind.as_str()).or_default() += 1;
        }
        let mut v = self.set_head_json(s);
        v["counts"] = json!({"items": self.set_items_now(&s.items).len(),
            "entries": s.entries.len(), "folders": s.folders.len(), "kinds": kinds});
        v
    }

    /// Campus `c` (its sync id) as answered: `{"campus", "name"}`, `name` `null` until
    /// it has said it.
    pub(crate) fn campus_json(&self, c: &str) -> Value {
        let name = self.campus_names.get(c).cloned().unwrap_or(Value::Null);
        json!({"campus": c, "name": name})
    }

    /// Entry `e` of set `s` as answered ([`entry_json`](Self::entry_json)), with the
    /// folder it is in (`"folder"`, "" the top).
    pub(crate) fn entry_in(&self, s: &Set, e: &SetEntry) -> Value {
        self.entry_json_in(e, s.list_of(&e.id).unwrap_or(""))
    }

    /// Entry `e` as answered ([`entry_json`](Self::entry_json)), with `"folder"`.
    fn entry_json_in(&self, e: &SetEntry, folder: &str) -> Value {
        let mut v = self.entry_json(e);
        v["folder"] = json!(folder);
        v
    }

    /// Entry `e` as answered: its item through its aliases, `"missing": true` when that
    /// item isn't in the library now (in the trash, or gone); the second of two kept
    /// twice with `"conflict_by": {"campus", "name", "at"}` when that is known (`at`: when
    /// that campus made its change, the second's `changed`); `"changed"` null when not
    /// known.
    pub(crate) fn entry_json(&self, e: &SetEntry) -> Value {
        let mut v = e.to_json();
        if e.changed == 0 {
            v["changed"] = Value::Null;
        }
        if let Some(g) = self.far_gone.get(&e.id) {
            v["gone_at"] = g.clone();
        }
        if let Some(c) = &e.conflict_by {
            v["conflict_by"] = self.campus_json(c);
            v["conflict_by"]["at"] = v["changed"].clone();
        }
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
    /// ones in order; `sets {"id"}`: that set. `"kinds"`: only entries of those kinds;
    /// `"brief": true`: each without what it holds, with its counts
    /// ([`set_brief_json`](Self::set_brief_json)).
    fn sets_answer(&self, who: &Caller, v: &Value) -> Result<Value, String> {
        let kinds = kinds_asked(v);
        let kinds = kinds.as_deref();
        let brief = v["brief"] == true;
        let answer = |s: &Set| {
            if brief {
                self.set_brief_json(s)
            } else {
                self.set_json_of(s, kinds)
            }
        };
        if let Some(id) = v["id"].as_str() {
            return self
                .sets
                .get(id)
                .filter(|_| self.may_see_set(who, id))
                .map(answer)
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
            .map(answer)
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
    pub(crate) fn set_to_edit(&self, who: &Caller, v: &Value, id: &str) -> Result<&Set, String> {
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
            Some(p) => self.sets.edit(p).map(|(s, _)| &mut s.children),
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
        self.sets.edit(id).map_or(0, |(s, _)| {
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
            if let Some((x, _)) = self.sets.edit(&id) {
                x.name = n;
            }
            told.push(("renamed", json!({})));
        }
        if let Some(h) = new_holder {
            if let Some((x, _)) = self.sets.edit(&id) {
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
                if let Some((x, _)) = self.sets.edit(&id) {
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
            if let Some((x, _)) = self.sets.edit(&id) {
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
        // (What was put in a list, and the lists whose order changed, stamped; the
        // layout's time with them.)
        let lists = self.sets[&id].layout.clone();
        self.set_items_put(&id, now, &folder, &added);
        if let Some(x) = self.sets.get_mut(&id) {
            let st = stamp_moves(x, &lists, who, v);
            if reordered && !st.any {
                stamp_layout(x, who, v);
            }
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
    /// "entries", "rev", "added", "removed", "changed"}` (`added` and `changed` as `[{"id",
    /// "rev"}]`), and `"conflicts"`: those added or changed that are the second of two
    /// entries changed at once (`[{"id", "conflict_of", "conflict_by"?}]`), when there are
    /// any. In parts of at most [`MAX_SET_EVENT_IDS`] ids
    /// ([`set_tell_parts`](Self::set_tell_parts)).
    pub(crate) fn set_tell_entries(
        &mut self,
        id: &str,
        rev: u64,
        added: &[String],
        removed: &[String],
        changed: &[String],
    ) {
        self.set_tell_entries_chosen(id, rev, added, removed, changed, None);
    }

    /// [`set_tell_entries`](Self::set_tell_entries), and `"chosen"`: the entry a choice
    /// between two kept twice settled ([`set_entry_choose`](Self::set_entry_choose)).
    pub(crate) fn set_tell_entries_chosen(
        &mut self,
        id: &str,
        rev: u64,
        added: &[String],
        removed: &[String],
        changed: &[String],
        chosen: Option<&str>,
    ) {
        let s = self.sets.get(id);
        let with_rev = |ids: &[String]| -> Vec<Value> {
            ids.iter()
                .map(|e| {
                    let r = s.and_then(|s| s.entries.get(e)).map_or(0, |e| e.rev);
                    json!({"id": e, "rev": r})
                })
                .collect()
        };
        let fields = vec![
            ("added", with_rev(added)),
            ("removed", removed.iter().map(|r| json!(r)).collect()),
            ("changed", with_rev(changed)),
        ];
        let mut parts = in_parts(fields);
        for p in &mut parts {
            let conflicts: Vec<Value> = ["added", "changed"]
                .iter()
                .flat_map(|k| p[*k].as_array().into_iter().flatten())
                .filter_map(|x| {
                    let e = x["id"].as_str()?;
                    let n = s?.entries.get(e)?;
                    let c = n.conflict_of.as_ref()?;
                    let mut v = json!({"id": e, "conflict_of": c});
                    if let Some(by) = &n.conflict_by {
                        v["conflict_by"] = self.campus_json(by);
                        v["conflict_by"]["at"] = if n.changed == 0 {
                            Value::Null
                        } else {
                            json!(n.changed)
                        };
                    }
                    Some(v)
                })
                .collect();
            if !conflicts.is_empty() {
                p.insert("conflicts".into(), json!(conflicts));
            }
        }
        if let (Some(c), Some(last)) = (chosen, parts.last_mut()) {
            last.insert("chosen".into(), json!(c));
        }
        self.set_tell_parts(id, rev, "entries", parts);
    }

    /// Tells set `id`'s layout changed (at revision `rev`) on the feed: `{"what":
    /// "layout", "rev", "moved", "ordered"}`, `"folders": {"added", "changed",
    /// "removed"}` when folders were, and `"replaced": {"at", "by", "folder"}` when a
    /// list's order given since its maker saw the layout was replaced (that order's time,
    /// whose it was, and the list). In parts of at most [`MAX_SET_EVENT_IDS`] ids.
    pub(crate) fn set_tell_layout(&mut self, id: &str, rev: u64, told: LayoutTold) {
        let strs = |l: Vec<String>| l.into_iter().map(Value::String).collect::<Vec<_>>();
        let folders = !(told.folders_added.is_empty()
            && told.folders_changed.is_empty()
            && told.folders_removed.is_empty());
        let mut parts = in_parts(vec![
            ("moved", strs(told.moved)),
            ("ordered", strs(told.ordered)),
            ("added", strs(told.folders_added)),
            ("changed", strs(told.folders_changed)),
            ("removed", strs(told.folders_removed)),
        ]);
        for p in &mut parts {
            let f: serde_json::Map<String, Value> = ["added", "changed", "removed"]
                .iter()
                .filter_map(|k| Some(((*k).to_owned(), p.remove(*k)?)))
                .collect();
            if folders {
                p.insert("folders".into(), Value::Object(f));
            }
        }
        if let (Some(r), Some(last)) = (told.replaced, parts.last_mut()) {
            last.insert("replaced".into(), r);
        }
        self.set_tell_parts(id, rev, "layout", parts);
    }

    /// Tells set `id`'s change `what` (at revision `rev`) in `parts`, one event each: all
    /// but the last with `"more": true`, the last with `"more": false` when there are
    /// several.
    fn set_tell_parts(
        &mut self,
        id: &str,
        rev: u64,
        what: &str,
        parts: Vec<serde_json::Map<String, Value>>,
    ) {
        let n = parts.len();
        for (i, mut p) in parts.into_iter().enumerate() {
            if n > 1 {
                p.insert("more".into(), json!(i + 1 < n));
            }
            self.set_tell(id, rev, what, Value::Object(p));
        }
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
    /// top). `set_entries {ids}` → [`set_entries_by_id`](Self::set_entries_by_id).
    fn set_entries_answer(&self, who: &Caller, v: &Value) -> Result<Value, String> {
        if has(v, "ids") {
            return self.set_entries_by_id(who, v);
        }
        let id = v["set"].as_str().unwrap_or("");
        let s = self
            .sets
            .get(id)
            .filter(|_| self.may_see_set(who, id))
            .ok_or(NO_SUCH_SET)?;
        let ids: Vec<(&str, &str)> = if v["folder"].is_null() {
            set_walk_in(s)
        } else {
            let f = folder_in(s, v, "folder")?;
            s.layout
                .get_key_value(&f)
                .into_iter()
                .flat_map(|(k, l)| l.iter().map(move |x| (x.as_str(), k.as_str())))
                .collect()
        };
        let kinds = kinds_asked(v);
        let entries: Vec<Value> = ids
            .iter()
            .filter_map(|(x, f)| Some((s.entries.get(*x)?, *f)))
            .filter(|(e, _)| kinds.as_ref().is_none_or(|k| k.contains(&e.kind)))
            .map(|(e, f)| self.entry_json_in(e, f))
            .collect();
        Ok(json!({ "entries": entries }))
    }

    /// `set_entries {ids}` (at most [`MAX_SET_ENTRIES_ASKED`], of any sets) →
    /// `{"entries": [entry + "set"], "missing": [ids]}`, in the order asked; an id that is
    /// no entry, or one of a set `who` may not see, is among `missing`.
    fn set_entries_by_id(&self, who: &Caller, v: &Value) -> Result<Value, String> {
        let Some(given) = v["ids"].as_array() else {
            return Err("ids: a list of entries' ids".into());
        };
        if given.len() > MAX_SET_ENTRIES_ASKED {
            return Err(format!("ids: at most {MAX_SET_ENTRIES_ASKED}"));
        }
        let mut asked: Vec<&str> = Vec::new();
        let mut wanted: HashSet<&str> = HashSet::new();
        for x in given {
            let x = x.as_str().ok_or("ids: a list of entries' ids")?;
            if wanted.insert(x) {
                asked.push(x);
            }
        }
        // (Each set looked through once: by its entries or by the ids, the fewer.)
        let mut found: HashMap<&str, Vec<Value>> = HashMap::new();
        for s in self.sets.values() {
            let mine: Vec<&SetEntry> = if s.entries.len() < wanted.len() {
                s.entries
                    .values()
                    .filter(|e| wanted.contains(e.id.as_str()))
                    .collect()
            } else {
                asked.iter().filter_map(|i| s.entries.get(*i)).collect()
            };
            if mine.is_empty() || !self.may_see_set(who, &s.id) {
                continue;
            }
            // (The lists of those found only, not of every id in the set.)
            let lists: HashMap<&str, &str> = s
                .layout
                .iter()
                .flat_map(|(k, l)| l.iter().map(move |i| (i.as_str(), k.as_str())))
                .filter(|(i, _)| wanted.contains(i))
                .collect();
            for e in mine {
                let mut j = self.entry_json_in(e, lists.get(e.id.as_str()).copied().unwrap_or(""));
                j["set"] = json!(s.id);
                found.entry(e.id.as_str()).or_default().push(j);
            }
        }
        let (mut entries, mut missing) = (Vec::new(), Vec::new());
        for i in asked {
            match found.remove(i) {
                Some(e) => entries.extend(e),
                None => missing.push(i),
            }
        }
        Ok(json!({"entries": entries, "missing": missing}))
    }

    /// `set_entry_make {set, holder?, kind, name, item?, data?, folder?, at?}` → the entry:
    /// at place `at` in `folder` (as the caller sees it), else at its end.
    pub(crate) fn set_entry_make(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        // (Settled, so the new entry goes in its list without settling the whole set again.)
        self.sets.settle_unknown(&sid);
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
        let (x, touch) = self.sets.edit(&sid).ok_or(NO_SUCH_SET)?;
        let e = SetEntry {
            id: id.clone(),
            kind,
            name,
            item,
            data,
            rev: 1,
            changed: idn_common::epoch::millis(),
            ..Default::default()
        };
        x.entries.insert(id.clone(), e);
        let l = x.layout.entry(folder.clone()).or_default();
        l.insert(at.min(l.len()), id.clone());
        // (Put where it is now; the set stays settled: a new id in one list.)
        let t = stamp_layout(x, who, v);
        x.set_placed(&id, t);
        touch.entry(&id);
        touch.list(&folder);
        let rev = self.set_raise(&sid);
        self.set_tell_entries(&sid, rev, std::slice::from_ref(&id), &[], &[]);
        let s = &self.sets[&sid];
        Ok(self.entry_json_in(&s.entries[&id], &folder))
    }

    /// `set_entry_change {set, holder?, id, rev?, overwrite?, name?, kind?, item?, data?}`
    /// → the entry (`item` or `data` `null`: taken away). Refused as changed elsewhere,
    /// with the entry as it is now, when it changed since `rev` (unless `overwrite`). A
    /// change ends a pairing of two entries changed at once, on both.
    fn set_entry_change(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        self.set_entry_change_with(who, v, false)
    }

    /// [`set_entry_change`](Self::set_entry_change); `content`: its item's bytes were
    /// replaced along with it, a change of the entry even when nothing else of it changes
    /// ([`crate::replace`]).
    pub(crate) fn set_entry_change_with(
        &mut self,
        who: &Caller,
        v: &Value,
        content: bool,
    ) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        if v["folder"].is_string() {
            // (Settled, so a move changes only the list it leaves and the one it joins.)
            self.sets.settle_unknown(&sid);
        }
        let s = self.set_to_edit(who, v, &sid)?;
        let id = v["id"].as_str().unwrap_or("").to_owned();
        let e = s
            .entries
            .get(&id)
            .ok_or_else(|| format!("no such entry in the set ({id})"))?;
        if !index::rev_ok(v, e.rev) {
            return Err(index::changed_elsewhere(&self.entry_in(s, e)));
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
        n.conflict_by = None;
        let paired = s
            .entries
            .values()
            .any(|o| o.conflict_of.as_deref() == Some(id.as_str()));
        // A move: into folder `folder` ("" the top), at place `at` there (as the caller
        // sees it), else at its end. (The list it is in, and the one it goes to as it
        // will be.)
        let moved = if v["folder"].is_string() {
            let to = folder_in(s, v, "folder")?;
            let from = s.list_of(&id).map(str::to_owned);
            let mut l = s.layout.get(&to).cloned().unwrap_or_default();
            l.retain(|x| *x != id);
            let at = place(&l, v["at"].as_u64(), |x| self.layout_shows(s, x)).min(l.len());
            l.insert(at, id.clone());
            (from.as_deref() != Some(to.as_str()) || s.layout.get(&to) != Some(&l))
                .then_some((from, to, l))
        } else {
            None
        };
        let changed_entry = n != *e || paired || content;
        if !changed_entry && moved.is_none() {
            return Ok(self.entry_in(s, e));
        }
        n.rev = e.rev + 1;
        n.changed = idn_common::epoch::millis();
        let (x, touch) = self.sets.edit(&sid).ok_or(NO_SUCH_SET)?;
        let mut changed = Vec::new();
        if changed_entry {
            x.entries.insert(id.clone(), n);
            changed.push(id.clone());
            changed.extend(end_conflicts(x, &BTreeSet::from([id.clone()])));
            touch.entries(&changed);
        }
        let told = moved.map(|(from, to, l)| {
            // (As settling and stamping the whole layout would leave it, the set settled
            // before: put in another list, it is stamped as placed there; moved inside its
            // list, that list as ordered.)
            let t = x.time_now();
            let mut st = index::Stamped {
                any: true,
                ..Default::default()
            };
            if from.as_deref() == Some(to.as_str()) {
                x.set_ordered(&to, t);
                st.ordered.push(to.clone());
            } else {
                if let Some(f) = &from {
                    if let Some(fl) = x.layout.get_mut(f) {
                        fl.retain(|i| *i != id);
                    }
                    touch.list(f);
                    st.moved.push(id.clone());
                }
                x.set_placed(&id, t);
            }
            if !x.layout.contains_key(&to) {
                x.set_ordered(&to, t);
            }
            x.layout.insert(to.clone(), l);
            touch.list(&to);
            x.layout_by = layout_by(who, v);
            LayoutTold::from(st)
        });
        let rev = self.set_raise(&sid);
        if !changed.is_empty() {
            self.set_tell_entries(&sid, rev, &[], &[], &changed);
        }
        if let Some(t) = told {
            self.set_tell_layout(&sid, rev, t);
        }
        let s = &self.sets[&sid];
        Ok(self.entry_in(s, &s.entries[&id]))
    }

    /// `set_entry_delete {set, holder?, ids}` → `{"deleted": [ids]}`. Their items stay in
    /// the library. Refused, nothing deleted, when one isn't an entry of the set.
    pub(crate) fn set_entry_delete(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        // (Settled, so the entries leave their lists without settling the whole set again.)
        self.sets.settle_unknown(&sid);
        let s = self.set_to_edit(who, v, &sid)?;
        let Some(given) = v["ids"].as_array() else {
            return Err("ids: a list of the set's entries' ids".into());
        };
        let mut ids: Vec<String> = Vec::new();
        let mut once: HashSet<&str> = HashSet::new();
        let mut unknown = Vec::new();
        for x in given {
            match x.as_str().filter(|x| s.entries.contains_key(*x)) {
                Some(x) if once.insert(x) => ids.push(x.to_owned()),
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
        let (x, touch) = self.sets.edit(&sid).ok_or(NO_SUCH_SET)?;
        for i in &ids {
            x.entries.remove(i);
            x.placed.remove(i);
        }
        // (Out of the lists they were in, as settling would take them: one look over the
        // lists.)
        for (k, l) in x.layout.iter_mut() {
            let n = l.len();
            l.retain(|i| !once.contains(i.as_str()));
            if l.len() != n {
                touch.list(k);
            }
        }
        let changed = end_conflicts(x, &ids.iter().cloned().collect());
        touch.entries(ids.iter().chain(&changed));
        let rev = self.set_raise(&sid);
        self.set_tell_entries(&sid, rev, &[], &ids, &changed);
        Ok(json!({ "deleted": ids }))
    }

    /// `set_folder_make {set, holder?, name, parent?, data?, at?}` → the folder: in folder
    /// `parent` ("" or none: the set's top), at place `at` there, else at its end.
    fn set_folder_make(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        // (Settled, so the new folder goes in its list without settling the whole set
        // again.)
        self.sets.settle_unknown(&sid);
        let s = self.set_to_edit(who, v, &sid)?;
        let name = part_name_of(v)?;
        let data = entry_data_of(v)?;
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
        let (x, touch) = self.sets.edit(&sid).ok_or(NO_SUCH_SET)?;
        x.folders.insert(
            id.clone(),
            SetFolder {
                id: id.clone(),
                name,
                parent: (!parent.is_empty()).then(|| parent.clone()),
                data,
                changed: 0,
            },
        );
        let l = x.layout.entry(parent.clone()).or_default();
        l.insert(at.min(l.len()), id.clone());
        x.layout.insert(id.clone(), Vec::new());
        // (It, its list and its name all new now; the set stays settled: a new folder in
        // one list, with a list of its own.)
        let t = stamp_layout(x, who, v);
        x.set_placed(&id, t);
        x.set_ordered(&id, t);
        x.set_folder_changed(&id, t);
        touch.folder(&id);
        touch.list(&parent);
        touch.list(&id);
        let rev = self.set_raise(&sid);
        self.set_tell_layout(
            &sid,
            rev,
            LayoutTold {
                folders_added: vec![id.clone()],
                ..Default::default()
            },
        );
        Ok(self.folder_json(&self.sets[&sid].folders[&id]))
    }

    /// `set_folder_change {set, holder?, id, name?, data?}` → the folder: renamed, its data
    /// changed (`null` takes it away).
    fn set_folder_change(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_edit(who, v, &sid)?;
        let id = v["id"].as_str().unwrap_or("").to_owned();
        let f = s
            .folders
            .get(&id)
            .ok_or_else(|| format!("no such folder in the set ({id})"))?;
        let mut n = f.clone();
        if !v["name"].is_null() {
            n.name = part_name_of(v)?;
        }
        if has(v, "data") {
            n.data = entry_data_of(v)?;
        }
        if n == *f {
            return Ok(self.folder_json(f));
        }
        let (x, touch) = self.sets.edit(&sid).ok_or(NO_SUCH_SET)?;
        let t = stamp_layout(x, who, v);
        n.changed = t;
        x.folders.insert(id.clone(), n);
        touch.folder(&id);
        let rev = self.set_raise(&sid);
        self.set_tell_layout(
            &sid,
            rev,
            LayoutTold {
                folders_changed: vec![id.clone()],
                ..Default::default()
            },
        );
        Ok(self.folder_json(&self.sets[&sid].folders[&id]))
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
        // (What moved up a level put there now.)
        let t = stamp_layout(&mut x, who, v);
        let mut told = LayoutTold::from(x.stamp_since(&s.layout, t));
        told.folders_removed.clone_from(&deleted);
        let removed: Vec<String> = self.set_items_kept(&gone_items);
        // (Compared whole at the next write: only the parts that differ are written.)
        self.sets.insert(sid.clone(), x);
        self.sets.mark_settled(&sid);
        let rev = self.set_raise(&sid);
        self.set_tell_layout(&sid, rev, told);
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
    /// the last to arrive holds. What it put in another list is stamped as placed now, a
    /// list whose order it changed as ordered now. One sent with a `layout_at` older than
    /// the order it changed of a list (given since its maker last looked) answers, and is
    /// told with, `"replaced": {"at", "by", "folder"}`: that list's order it replaced. A
    /// move alone replaces nothing.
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
        let t = stamp_layout(&mut n, who, v);
        let mut told: LayoutTold = n.stamp_since(&s.layout, t).into();
        // A list's order given since the caller saw the layout, that this one's replaces:
        // said, with whose it was when it is the layout's newest change.
        told.replaced = v["layout_at"].as_u64().and_then(|seen| {
            let f = told.ordered.iter().find(|f| s.ordered_at(f) > seen)?;
            let at = s.ordered_at(f);
            let by = s
                .layout_by
                .clone()
                .filter(|_| at == s.layout_at)
                .unwrap_or_else(|| json!({}));
            Some(json!({"at": at, "by": by, "folder": f}))
        });
        let replaced = told.replaced.clone();
        // (Compared whole at the next write: only the parts that differ are written.)
        self.sets.insert(sid.clone(), n);
        self.sets.mark_settled(&sid);
        let rev = self.set_raise(&sid);
        self.set_tell_layout(&sid, rev, told);
        let mut answer = self.set_json(&self.sets[&sid]);
        if let Some(r) = replaced {
            answer["replaced"] = r;
        }
        Ok(answer)
    }

    /// `set_entry_choose {set, holder?, id, take}` → the entry. Of two entries kept twice
    /// (the first, and the second whose `conflict_of` names it; `id` either), `take`
    /// `"first"` keeps the first's content, `"second"` the second's (`"theirs"` and
    /// `"mine"` the same two): as the sync keeps them, the same at every campus, the second
    /// holds the change of the campus its `conflict_by` names. What is chosen ends under
    /// the first's id, without `conflict_of`, with `chosen_at` now;
    /// the second is gone from the set; the content not chosen is kept as a version
    /// (`replaced`, `"what": "entry"`, of the first; [`entry_put_back`](Self::entry_put_back)
    /// gives it back). Told as `entries` with `changed`, `removed` and `chosen`.
    pub(crate) fn set_entry_choose(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        const NOT_A_PAIR: &str = "not one of two entries kept twice";
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_edit(who, v, &sid)?;
        let first_taken = match v["take"].as_str().unwrap_or("") {
            "first" | "theirs" => true,
            "second" | "mine" => false,
            _ => return Err("take: first or second".into()),
        };
        let id = v["id"].as_str().unwrap_or("");
        let e = s
            .entries
            .get(id)
            .ok_or_else(|| format!("no such entry in the set ({id})"))?;
        let (first, second) = match &e.conflict_of {
            Some(f) => (s.entries.get(f).ok_or(NOT_A_PAIR)?, e),
            None => {
                let mut beside = s
                    .entries
                    .values()
                    .filter(|o| o.conflict_of.as_deref() == Some(id));
                let second = beside.next().ok_or(NOT_A_PAIR)?;
                if beside.next().is_some() {
                    return Err(
                        "more than one entry is kept beside it: name the one to choose".into(),
                    );
                }
                (e, second)
            }
        };
        let (kept, dropped) = if first_taken {
            (first, second)
        } else {
            (second, first)
        };
        let chosen = SetEntry {
            id: first.id.clone(),
            kind: kept.kind.clone(),
            name: kept.name.clone(),
            item: kept.item.clone(),
            data: kept.data.clone(),
            rev: first.rev.max(second.rev) + 1,
            conflict_of: None,
            conflict_by: None,
            chosen_at: idn_common::epoch::millis().max(first.chosen_at + 1),
            // (When the content kept was made: a choice is no change of it.)
            changed: kept.changed,
        };
        let mut was = dropped.to_json();
        was["set"] = json!(sid);
        let (first, second) = (first.id.clone(), second.id.clone());
        self.keep_replaced("entry", &first, was, &who.label());
        let x = self.sets.get_mut(&sid).ok_or(NO_SUCH_SET)?;
        x.entries.remove(&second);
        x.entries.insert(first.clone(), chosen);
        let mut changed = vec![first.clone()];
        changed.extend(end_conflicts(
            x,
            &BTreeSet::from([first.clone(), second.clone()]),
        ));
        x.settle();
        let rev = self.set_raise(&sid);
        self.set_tell_entries_chosen(&sid, rev, &[], &[second], &changed, Some(first.as_str()));
        let s = &self.sets[&sid];
        Ok(self.entry_in(s, &s.entries[&first]))
    }

    /// Entry `r.of` of set `r.was["set"]` given back what version `r` (its [`SetEntry`]
    /// JSON as kept, with `"set"`) had: its kind, name, item and data. Refused as any
    /// change to it would be (`holder`: the set's owner; `seen`: the entry's `rev` as last
    /// seen), or when it is gone. What it had is kept first as a version by `by`. Told as
    /// `entries` `changed`. The entry now.
    pub(crate) fn entry_put_back(
        &mut self,
        who: &Caller,
        r: &Replaced,
        seen: Rev,
        holder: Option<&str>,
        by: &str,
    ) -> Result<Value, String> {
        let sid = r.was["set"].as_str().unwrap_or("").to_owned();
        if !self.sets.contains_key(&sid) {
            return Err("the set is no longer in the library".into());
        }
        let s = self.set_to_edit(who, &json!({ "holder": holder }), &sid)?;
        let e = s
            .entries
            .get(&r.of)
            .ok_or("the entry is no longer in the set")?;
        if !seen.ok(e.rev) {
            return Err(index::changed_elsewhere(&self.entry_in(s, e)));
        }
        let was = SetEntry::from_json(&r.was).ok_or("the version can't be read")?;
        let n = SetEntry {
            kind: was.kind,
            name: was.name,
            item: was.item,
            data: was.data,
            rev: e.rev + 1,
            conflict_of: None,
            conflict_by: None,
            changed: idn_common::epoch::millis(),
            ..e.clone()
        };
        let mut now = e.to_json();
        now["set"] = json!(sid);
        let id = e.id.clone();
        self.keep_replaced("entry", &id, now, by);
        let (x, touch) = self.sets.edit(&sid).ok_or(NO_SUCH_SET)?;
        x.entries.insert(id.clone(), n);
        let mut changed = vec![id.clone()];
        changed.extend(end_conflicts(x, &BTreeSet::from([id.clone()])));
        touch.entries(&changed);
        let rev = self.set_raise(&sid);
        self.set_tell_entries(&sid, rev, &[], &[], &changed);
        let s = &self.sets[&sid];
        Ok(self.entry_in(s, &s.entries[&id]))
    }

    /// `set_changes {since, set?}` → `{"events": [..], "seq"}`: the sets' events after
    /// place `since` that `who` may see (of set `set` only, when given), as the feed tells
    /// them; or `{"reset": true, "seq"}` when some after it are no longer kept
    /// ([`Index::set_changes`]): read the sets again then.
    fn set_changes_answer(&self, who: &Caller, v: &Value) -> Result<Value, String> {
        let since = v["since"].as_u64().unwrap_or(0);
        let only = v["set"].as_str();
        let Some(events) = self.set_changes(since) else {
            return Ok(json!({"reset": true, "seq": self.seq()}));
        };
        let events: Vec<Value> = events
            .into_iter()
            .filter(|c| only.is_none_or(|s| c.id == s))
            .filter(|c| self.may_see_set(who, &c.id))
            .map(crate::server::event_json)
            .collect();
        Ok(json!({"events": events, "seq": self.seq()}))
    }

    /// Set `v["set"]` as it is now kept (by `by`) as the version request `v` (a change of
    /// its entry `v["id"]`) replaces, when it overwrites a newer revision of that entry
    /// than it saw: the version's id.
    pub(crate) fn keep_entry_overwritten(&mut self, v: &Value, by: &str) -> Option<String> {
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
                            changed: n.changed,
                            ..e.clone()
                        } == *n =>
                    {
                        e.rev = n.rev;
                        e.changed = n.changed;
                    }
                    n => {
                        e.rev = e.rev.max(n.map_or(0, |n| n.rev)) + 1;
                        e.changed = idn_common::epoch::millis();
                    }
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
            // (The times as they are now; what the version puts elsewhere, orders
            // otherwise or names otherwise stamped now.)
            x.placed.clone_from(&now.placed);
            x.ordered.clone_from(&now.ordered);
            x.settle();
            let t = stamp_layout(x, who, &json!({ "holder": holder }));
            x.stamp_since(&now.layout, t);
            for f in x.folders.values_mut() {
                f.changed = match now.folders.get(&f.id) {
                    Some(n) if n.name == f.name && n.data == f.data => n.changed,
                    _ => t,
                };
            }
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
            if let Some((x, _)) = self.sets.edit(c) {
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

    /// Changes folder `id` of set `set`: `change` holds `{"name", "data"}` as wanted
    /// (`data` `null`: taken away), and `"holder"` as needed.
    pub fn set_folder_change(&self, set: &str, id: &str, change: Value) -> io::Result<SetFolder> {
        let mut p = payload(change);
        p["set"] = json!(set);
        p["id"] = json!(id);
        to_folder(self.ask_sets(kinds::SET_FOLDER_CHANGE, p)?)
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
    /// `"layout_at"` (the set's as last seen). The set now, and `{"at", "by", "folder"}`
    /// when the change replaced that list's order given since `layout_at` (the person may
    /// want to know).
    pub fn set_layout(&self, set: &str, how: Value) -> io::Result<(Set, Option<Value>)> {
        let mut p = payload(how);
        p["set"] = json!(set);
        let mut v = self.ask_sets(kinds::SET_LAYOUT, p)?;
        let replaced = v.as_object_mut().and_then(|o| o.remove("replaced"));
        Ok((to_set(v)?, replaced))
    }

    /// Entries `ids` of any sets (at most
    /// [`MAX_SET_ENTRIES_ASKED`](crate::index::MAX_SET_ENTRIES_ASKED)), each with the id
    /// of its set, in the order asked; and the ids that are no entry this caller may see.
    pub fn set_entries_by_id(&self, ids: &[String]) -> io::Result<(Vec<EntryOf>, Vec<String>)> {
        let v = self.ask_sets(kinds::SET_ENTRIES, json!({ "ids": ids }))?;
        let entries = v["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| Some((e["set"].as_str()?.to_owned(), SetEntry::from_json(e)?)))
            .collect();
        Ok((entries, answer_ids(&v, "missing")))
    }

    /// Every set this caller may see without what it holds (its `items`, `entries`,
    /// `folders` and `layout` empty), each with how much it holds; and the top-level
    /// sets' ids in order.
    pub fn sets_brief(&self) -> io::Result<(Vec<Brief>, Vec<String>)> {
        let v = self.ask_sets(kinds::SETS, json!({ "brief": true }))?;
        let sets = v["sets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| Some((Set::from_json(s)?, SetCounts::from_json(&s["counts"]))))
            .collect();
        Ok((sets, answer_ids(&v, "top")))
    }

    /// Set `id` without what it holds, and how much it holds ([`sets_brief`](Self::sets_brief)).
    pub fn set_brief(&self, id: &str) -> io::Result<(Set, SetCounts)> {
        let v = self.ask_sets(kinds::SETS, json!({"id": id, "brief": true}))?;
        let counts = SetCounts::from_json(&v["counts"]);
        Ok((to_set(v)?, counts))
    }

    /// Settles two entries of set `set` kept twice (`id` either of them): `take`
    /// `"first"` keeps the first's content, `"second"` the second's (the change of the
    /// campus its `conflict_by` names; `"theirs"` and `"mine"` the same two). The entry as
    /// chosen, under the first's id; the other is kept as a version
    /// ([`replaced`](Self::replaced)). `holder`: the set's owner, when it has one.
    pub fn set_entry_choose(
        &self,
        set: &str,
        id: &str,
        take: &str,
        holder: Option<&str>,
    ) -> io::Result<SetEntry> {
        to_entry(self.ask_sets(
            kinds::SET_ENTRY_CHOOSE,
            json!({"set": set, "id": id, "take": take, "holder": holder}),
        )?)
    }

    /// The sets' events after place `since` (of set `set` only, when given) and the place
    /// now; `true` when some after `since` are no longer kept (none given then: read the
    /// sets again).
    pub fn set_changes(
        &self,
        since: u64,
        set: Option<&str>,
    ) -> io::Result<(Vec<crate::Change>, u64, bool)> {
        let v = self.ask_sets(kinds::SET_CHANGES, json!({"since": since, "set": set}))?;
        let events = v["events"]
            .as_array()
            .into_iter()
            .flatten()
            .map(crate::Change::from_event)
            .collect();
        Ok((events, v["seq"].as_u64().unwrap_or(0), v["reset"] == true))
    }
}

/// An entry with the id of the set it is in ([`Library::set_entries_by_id`]).
pub type EntryOf = (String, SetEntry);

/// A set without what it holds, with how much it holds ([`Library::sets_brief`]).
pub type Brief = (Set, SetCounts);

/// How much a set holds ([`Library::sets_brief`]): its media items (as they are now), its
/// entries, its folders, and its entries by kind.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SetCounts {
    pub items: u64,
    pub entries: u64,
    pub folders: u64,
    pub kinds: BTreeMap<String, u64>,
}

impl SetCounts {
    fn from_json(v: &Value) -> SetCounts {
        SetCounts {
            items: v["items"].as_u64().unwrap_or(0),
            entries: v["entries"].as_u64().unwrap_or(0),
            folders: v["folders"].as_u64().unwrap_or(0),
            kinds: v["kinds"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, n)| Some((k.clone(), n.as_u64()?)))
                .collect(),
        }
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

    /// The ids of list `v`: its strings, and the `"id"` of each object in it (the feed's
    /// `[{"id", "rev"}]`).
    fn strs(v: &Value) -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().or_else(|| x["id"].as_str()).map(str::to_owned))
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
                        ..Default::default()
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

        // Ann saw this layout; Bob gives the folder's list an order; Ann's order of it
        // still holds, and says Bob's was replaced. A move of hers replaces nothing.
        let seen = v["layout_at"].as_u64().unwrap();
        let bobs = lay(
            &bob,
            json!({"set": s, "folder": g, "order": [c, b, e], "layout_at": seen}),
        )
        .unwrap();
        assert!(bobs.get("replaced").is_none());
        let bob_at = bobs["layout_at"].as_u64().unwrap();
        let v = lay(
            &ann,
            json!({"set": s, "folder": g, "order": [e, c, b], "layout_at": seen}),
        )
        .unwrap();
        assert_eq!(
            v["replaced"],
            json!({"at": bob_at, "by": {"user": "bob"}, "folder": g})
        );
        assert_eq!(list(&v, &g), [e.clone(), c.clone(), b.clone()]);
        let last = told(&lib, &s).last().unwrap().clone();
        assert_eq!(last["what"], "layout");
        assert_eq!(last["replaced"], v["replaced"]);
        assert_eq!(strs(&last["ordered"]), std::slice::from_ref(&g));
        assert!(strs(&last["moved"]).is_empty());
        let v = lay(
            &ann,
            json!({"set": s, "move": [a], "to": g, "layout_at": seen}),
        )
        .unwrap();
        assert!(v.get("replaced").is_none());
        assert_eq!(list(&v, &g), [e.clone(), c.clone(), b.clone(), a.clone()]);
        let last = told(&lib, &s).last().unwrap().clone();
        assert_eq!(strs(&last["moved"]), std::slice::from_ref(a));
        assert!(strs(&last["ordered"]).is_empty() && last.get("replaced").is_none());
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
        // (As it was, but for when it last changed: now.)
        let plain = |v: &Value| -> Vec<Value> {
            let mut f = v["folders"].as_array().cloned().unwrap_or_default();
            for x in &mut f {
                x.as_object_mut().unwrap().remove("changed");
            }
            f
        };
        assert_eq!(plain(&now), plain(&before));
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

    /// Each change to a set's entries, folders and layout is written as the parts it
    /// changed: the index read again from its files after each is the one in memory, and
    /// one entry changed writes far less than the set.
    #[test]
    fn a_sets_changes_are_written_part_by_part() {
        let base = idn_common::testing::TempDir::new("lib-sets-part-by-part");
        let (lib, ids, dir) = library(&base);
        let op = who("operator", "ann");
        let s = make(&lib, &op, json!({"name": "Parts"}));
        let same = |what: &str| {
            let back = Index::load(&dir).unwrap();
            let ix = lib.index.lock_ok();
            assert_eq!(back.sets[&s], ix.sets[&s], "{what}");
            assert!(back.sets == ix.sets, "{what}");
        };
        ask(
            &lib,
            &op,
            kinds::SET_ITEMS,
            json!({"id": s, "how": "add", "ids": [ids[0], ids[1]]}),
        )
        .unwrap();
        let many: Vec<String> = (0..60)
            .map(|n| {
                entry(
                    &lib,
                    &op,
                    json!({"set": s, "kind": "presentation", "name": format!("Entry {n}"),
                        "data": {"n": n}}),
                )
            })
            .collect();
        same("entries made");
        let f = folder(&lib, &op, &s, "Songs", "");
        same("a folder made");
        let g = folder(&lib, &op, &s, "Inner", &f);
        same("a folder in a folder");
        let journal = || {
            std::fs::metadata(dir.join(crate::META_DIR).join(index::JOURNAL_FILE))
                .map_or(0, |m| m.len())
        };
        let before = journal();
        ask(
            &lib,
            &op,
            kinds::SET_ENTRY_CHANGE,
            json!({"set": s, "id": many[3], "name": "Renamed"}),
        )
        .unwrap();
        same("an entry renamed");
        let wrote = journal().saturating_sub(before);
        assert!(wrote > 0 && wrote < 1500, "{wrote} bytes for one entry");
        for (what, v) in [
            (
                "an entry moved into a folder",
                json!({"set": s, "id": many[4], "folder": f}),
            ),
            (
                "another after it",
                json!({"set": s, "id": many[5], "folder": f}),
            ),
            (
                "one moved inside its folder",
                json!({"set": s, "id": many[5], "folder": f, "at": 0}),
            ),
            (
                "one into the folder in it",
                json!({"set": s, "id": many[6], "folder": g}),
            ),
            (
                "one back to the top",
                json!({"set": s, "id": many[4], "folder": ""}),
            ),
        ] {
            ask(&lib, &op, kinds::SET_ENTRY_CHANGE, v).unwrap();
            same(what);
        }
        ask(
            &lib,
            &op,
            kinds::SET_FOLDER_CHANGE,
            json!({"set": s, "id": f, "name": "Hymns"}),
        )
        .unwrap();
        same("a folder renamed");
        let mut top = list(&one(&lib, &op, &s), "");
        top.reverse();
        ask(
            &lib,
            &op,
            kinds::SET_LAYOUT,
            json!({"set": s, "folder": "", "order": top}),
        )
        .unwrap();
        same("the top's order given");
        ask(
            &lib,
            &op,
            kinds::SET_LAYOUT,
            json!({"set": s, "move": [many[7], ids[0]], "to": g}),
        )
        .unwrap();
        same("moved by the layout");
        ask(
            &lib,
            &op,
            kinds::SET_ENTRY_DELETE,
            json!({"set": s, "ids": [many[0], many[1]]}),
        )
        .unwrap();
        same("entries deleted");
        ask(
            &lib,
            &op,
            kinds::SET_FOLDER_DELETE,
            json!({"set": s, "id": g}),
        )
        .unwrap();
        same("a folder deleted, what it held moved up");
        ask(
            &lib,
            &op,
            kinds::SET_FOLDER_DELETE,
            json!({"set": s, "id": f, "with_contents": true}),
        )
        .unwrap();
        same("a folder deleted with what it held");
        ask(
            &lib,
            &op,
            kinds::SET_CHANGE,
            json!({"id": s, "name": "Easter"}),
        )
        .unwrap();
        same("the set renamed");
        entry(
            &lib,
            &op,
            json!({"set": s, "kind": "playlist", "name": "Late"}),
        );
        same("one more entry made");
        lib.close().unwrap();
    }

    /// Entries asked for by id, of any sets: each with its set and its folder, in the
    /// order asked; unknown ones, and those of sets the caller may not see, missing; at
    /// most [`MAX_SET_ENTRIES_ASKED`]. Sets answered briefly: without what they hold, with
    /// how much.
    #[test]
    fn entries_by_id_and_sets_in_brief() {
        let base = idn_common::testing::TempDir::new("lib-sets-by-id");
        let (lib, ids, _) = library(&base);
        let (ann, val) = (who("operator", "ann"), who("viewer", "val"));
        let open = make(&lib, &ann, json!({"name": "Open"}));
        let shut = make(
            &lib,
            &ann,
            json!({"name": "Shut", "rights": {"see": ["ann"], "edit": ["ann"]}}),
        );
        let f = folder(&lib, &ann, &open, "Songs", "");
        let e1 = entry(
            &lib,
            &ann,
            json!({"set": open, "kind": "show", "name": "One", "folder": f}),
        );
        let e2 = entry(
            &lib,
            &ann,
            json!({"set": open, "kind": "deck", "name": "Two"}),
        );
        let e3 = entry(
            &lib,
            &ann,
            json!({"set": shut, "kind": "show", "name": "Three"}),
        );
        let unknown = "00000000000000aa";
        let by_id =
            |w: &Caller, ids: Value| ask(&lib, w, kinds::SET_ENTRIES, json!({ "ids": ids }));
        let got = |v: &Value| -> Vec<(String, String, String)> {
            v["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| {
                    let s = |k: &str| e[k].as_str().unwrap().to_owned();
                    (s("id"), s("set"), s("folder"))
                })
                .collect()
        };
        let v = by_id(&ann, json!([e2, unknown, e1, e3, e2])).unwrap();
        assert_eq!(
            got(&v),
            [
                (e2.clone(), open.clone(), String::new()),
                (e1.clone(), open.clone(), f.clone()),
                (e3.clone(), shut.clone(), String::new())
            ]
        );
        assert_eq!(strs(&v["missing"]), [unknown]);
        // (A set the viewer may not see: its entry is missing.)
        let v = by_id(&val, json!([e3, e1])).unwrap();
        assert_eq!(got(&v), [(e1.clone(), open.clone(), f.clone())]);
        assert_eq!(strs(&v["missing"]), std::slice::from_ref(&e3));
        let many: Vec<String> = (0..=MAX_SET_ENTRIES_ASKED)
            .map(|n| format!("{n:016x}"))
            .collect();
        assert!(by_id(&ann, json!(many)).unwrap_err().contains("at most"));

        // In brief: no items, entries, folders or layout; how many of each.
        ask(
            &lib,
            &ann,
            kinds::SET_ITEMS,
            json!({"id": open, "how": "add", "ids": [ids[0], ids[1]]}),
        )
        .unwrap();
        let b = ask(&lib, &ann, kinds::SETS, json!({"id": open, "brief": true})).unwrap();
        for k in ["items", "entries", "folders", "layout"] {
            assert!(b.get(k).is_none(), "{k}: {b}");
        }
        assert_eq!(
            b["counts"],
            json!({"items": 2, "entries": 2, "folders": 1, "kinds": {"deck": 1, "show": 1}})
        );
        let full = one(&lib, &ann, &open);
        for k in ["name", "rev", "layout_at", "parent", "children"] {
            assert_eq!(b[k], full[k], "{k}");
        }
        let all = ask(&lib, &val, kinds::SETS, json!({"brief": true})).unwrap();
        let sets = all["sets"].as_array().unwrap();
        assert_eq!(sets.len(), 1, "only the set the viewer may see: {all}");
        assert_eq!(sets[0]["counts"]["entries"], 2);
        assert!(sets[0].get("entries").is_none());
        lib.close().unwrap();
    }

    /// A folder carries a program's data (an entry's limits), made with it or changed
    /// without a name; `null` takes it away; a change that changes nothing is not told.
    #[test]
    fn a_folder_carries_data_and_changes_without_a_name() {
        let base = idn_common::testing::TempDir::new("lib-sets-folder-data");
        let (lib, _, dir) = library(&base);
        let op = who("operator", "ann");
        let s = make(&lib, &op, json!({"name": "Service"}));
        let v = ask(
            &lib,
            &op,
            kinds::SET_FOLDER_MAKE,
            json!({"set": s, "name": "Songs", "data": {"colour": "blue"}}),
        )
        .unwrap();
        assert_eq!(v["data"], json!({"colour": "blue"}));
        let f = id_of(&v);
        let made = v["changed"].as_u64().unwrap();
        let last = told(&lib, &s).last().unwrap().clone();
        assert_eq!(strs(&last["folders"]["added"]), std::slice::from_ref(&f));
        let change = |c: Value| ask(&lib, &op, kinds::SET_FOLDER_CHANGE, c);
        let v = change(json!({"set": s, "id": f, "data": {"colour": "red"}})).unwrap();
        assert_eq!(
            (&v["name"], &v["data"]),
            (&json!("Songs"), &json!({"colour": "red"}))
        );
        assert!(v["changed"].as_u64().unwrap() > made);
        let last = told(&lib, &s).last().unwrap().clone();
        assert_eq!(last["what"], "layout");
        assert_eq!(strs(&last["folders"]["changed"]), std::slice::from_ref(&f));
        let v = change(json!({"set": s, "id": f, "data": null})).unwrap();
        assert!(v.get("data").is_none());
        // (Nothing new: nothing told.)
        let n = told(&lib, &s).len();
        change(json!({"set": s, "id": f, "name": "Songs"})).unwrap();
        change(json!({"set": s, "id": f})).unwrap();
        assert_eq!(told(&lib, &s).len(), n);
        // Held to an entry's limits.
        let big = "x".repeat(index::MAX_DATA);
        let e = change(json!({"set": s, "id": f, "data": big})).unwrap_err();
        assert!(e.contains("data"), "{e}");
        let e = ask(
            &lib,
            &op,
            kinds::SET_FOLDER_MAKE,
            json!({"set": s, "name": "x", "data": big}),
        )
        .unwrap_err();
        assert!(e.contains("data"), "{e}");
        // Kept through a close and an open.
        change(json!({"set": s, "id": f, "data": [1, 2]})).unwrap();
        let before = one(&lib, &op, &s);
        lib.close().unwrap();
        let lib = LibraryServer::open(&dir, "Sets").unwrap();
        let after = one(&lib, &op, &s);
        assert_eq!(after["folders"], before["folders"]);
        assert_eq!(after["folders"][0]["data"], json!([1, 2]));
        lib.close().unwrap();
    }

    /// Each thing in a set carries when it was put in its list, each list when its order
    /// was given: stamped by the calls that do so and by no others; `layout_at` the newest
    /// of them; an entry answers the folder it is in and moves with `set_entry_change`.
    #[test]
    fn where_things_are_carries_its_own_times() {
        let base = idn_common::testing::TempDir::new("lib-sets-placed");
        let (lib, ids, _) = library(&base);
        let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
        let op = who("operator", "ann");
        let s = make(&lib, &op, json!({"name": "Service"}));
        let times = || {
            let ix = lib.index.lock_ok();
            let x = &ix.sets[&s];
            (x.placed.clone(), x.ordered.clone(), x.layout_at)
        };
        let it = |v: Value| ask(&lib, &op, kinds::SET_ITEMS, v).unwrap();
        let lay = |v: Value| ask(&lib, &op, kinds::SET_LAYOUT, v).unwrap();
        let change = |v: Value| ask(&lib, &op, kinds::SET_ENTRY_CHANGE, v).unwrap();
        let f = folder(&lib, &op, &s, "Songs", "");
        let e = entry(
            &lib,
            &op,
            json!({"set": s, "kind": "show", "name": "One", "folder": f}),
        );
        it(json!({"id": s, "how": "add", "ids": [a, b]}));
        it(json!({"id": s, "how": "add", "ids": [c], "folder": f}));
        let (p0, o0, at0) = times();
        assert_eq!(p0.len(), 5);
        assert_eq!(o0.keys().collect::<Vec<_>>(), [&String::new(), &f]);
        assert!(p0.values().chain(o0.values()).all(|t| *t <= at0));
        assert_eq!(p0[c], at0, "the last put somewhere");

        // A move: what moved stamped, nothing else.
        lay(json!({"set": s, "move": [a], "to": f}));
        let (p1, o1, at1) = times();
        assert_eq!(p1[a], at1);
        assert!(p1[a] > p0[a]);
        for x in [&f, &e, b, c] {
            assert_eq!(p1[x], p0[x]);
        }
        assert_eq!(o1, o0);
        // An order: that list stamped, nothing moved.
        lay(json!({"set": s, "folder": f, "order": [a, c, e]}));
        let (p2, o2, at2) = times();
        assert_eq!(p2, p1);
        assert_eq!((o2[&f], o2[""]), (at2, o1[""]));
        // The items' order through `set_items`: the lists whose order changed.
        it(json!({"id": s, "how": "set", "ids": [c, a, b]}));
        let (p3, o3, at3) = times();
        assert_eq!(p3, p2);
        assert_eq!((o3[&f], o3[""]), (at3, o2[""]));

        // An entry moved by a change of it: to the top's end, its content and rev as
        // they were; told as a move.
        let v = change(json!({"set": s, "id": e, "folder": ""}));
        assert_eq!((&v["folder"], &v["rev"]), (&json!(""), &json!(1)));
        let (p4, _, at4) = times();
        assert_eq!(p4[&e], at4);
        let last = told(&lib, &s).last().unwrap().clone();
        assert_eq!(last["what"], "layout");
        assert_eq!(strs(&last["moved"]), std::slice::from_ref(&e));
        // Back into the folder, at its start, renamed with it.
        let v = change(json!({"set": s, "id": e, "folder": f, "at": 0, "name": "One!"}));
        assert_eq!((&v["folder"], &v["rev"]), (&json!(f), &json!(2)));
        let set = whole(&lib, &op, &s);
        assert_eq!(list(&set, &f), [e.clone(), c.clone(), a.clone()]);
        assert_eq!(set["entries"][0]["folder"], json!(f));
        assert!(set.get("placed").is_none() && set.get("ordered").is_none());
        let v = ask(
            &lib,
            &op,
            kinds::SET_ENTRIES,
            json!({"set": s, "folder": f}),
        )
        .unwrap();
        assert_eq!(v["entries"][0]["folder"], json!(f));
        // (Into a folder that isn't one: refused.)
        let r = ask(
            &lib,
            &op,
            kinds::SET_ENTRY_CHANGE,
            json!({"set": s, "id": e, "folder": "00000000000000aa"}),
        );
        assert!(r.unwrap_err().contains("no such folder"));

        // A folder deleted: what was in it moved up and stamped; its own times gone.
        let (p5, _, _) = times();
        ask(
            &lib,
            &op,
            kinds::SET_FOLDER_DELETE,
            json!({"set": s, "id": f}),
        )
        .unwrap();
        let (p6, o6, at6) = times();
        for x in [&e, a, c] {
            assert_eq!(p6[x], at6);
        }
        assert_eq!(p6[b], p5[b]);
        assert!(!p6.contains_key(&f) && !o6.contains_key(&f));
        let last = told(&lib, &s)
            .into_iter()
            .rfind(|t| t["what"] == "layout")
            .unwrap();
        let mut moved = strs(&last["moved"]);
        moved.sort();
        let mut want = vec![e.clone(), a.clone(), c.clone()];
        want.sort();
        assert_eq!(moved, want);
        assert_eq!(strs(&last["folders"]["removed"]), std::slice::from_ref(&f));
        // An entry made: put somewhere now, the layout's time with it.
        let e2 = entry(&lib, &op, json!({"set": s, "kind": "show", "name": "Two"}));
        let (p7, _, at7) = times();
        assert_eq!(p7[&e2], at7);
        assert!(at7 > at6);
        lib.close().unwrap();
    }

    /// Two entries kept twice settled by a choice: the content chosen under the first's
    /// id, the second gone, the other content kept as a version that gives it back; told
    /// with `chosen`. Refused for an entry not one of a pair, a bad `take`, or the first
    /// of more than one pair.
    #[test]
    fn a_choice_settles_an_entry_kept_twice() {
        let base = idn_common::testing::TempDir::new("lib-sets-choose");
        let (lib, _, _) = library(&base);
        let op = who("operator", "ann");
        let s = make(&lib, &op, json!({"name": "Sunday"}));
        let mk = |n: &str, data: Value| {
            entry(
                &lib,
                &op,
                json!({"set": s, "kind": "show", "name": n, "data": data}),
            )
        };
        // (A second beside `first`, as the sync makes one.)
        let pair = |first: &str, name: &str| -> String {
            let second = mk(name, json!({ "mine": name }));
            let mut ix = lib.index.lock_ok();
            let x = ix.sets.get_mut(&s).unwrap();
            x.entries.get_mut(&second).unwrap().conflict_of = Some(first.to_owned());
            let rev = ix.set_raise(&s);
            ix.set_tell_entries(&s, rev, std::slice::from_ref(&second), &[], &[]);
            second
        };
        let choose = |v: Value| ask(&lib, &op, kinds::SET_ENTRY_CHOOSE, v);
        let rev_of = |e: &str| lib.index.lock_ok().sets[&s].entries[e].rev;
        let p1 = mk("Theirs", json!({"theirs": true}));
        let lone = mk("Alone", Value::Null);
        let e = choose(json!({"set": s, "id": lone, "take": "mine"})).unwrap_err();
        assert!(e.contains("kept twice"), "{e}");
        let p2 = pair(&p1, "Mine");
        let e = choose(json!({"set": s, "id": p1, "take": "both"})).unwrap_err();
        assert!(e.contains("take"), "{e}");

        // Theirs, named by the second: the first's content stays, the second goes.
        let rev1 = rev_of(&p1).max(rev_of(&p2));
        let v = choose(json!({"set": s, "id": p2, "take": "theirs"})).unwrap();
        assert_eq!(
            (id_of(&v), &v["name"], &v["data"]),
            (p1.clone(), &json!("Theirs"), &json!({"theirs": true}))
        );
        assert!(v.get("conflict_of").is_none());
        assert!(v["chosen_at"].as_u64().unwrap() > 0);
        assert_eq!(v["rev"], rev1 + 1);
        let set = whole(&lib, &op, &s);
        assert_eq!(strs(&set["entries"]), [p1.clone(), lone.clone()]);
        let last = told(&lib, &s).last().unwrap().clone();
        assert_eq!(last["chosen"], json!(p1));
        assert_eq!(strs(&last["removed"]), std::slice::from_ref(&p2));
        assert_eq!(strs(&last["changed"]), std::slice::from_ref(&p1));
        assert_eq!(last["changed"][0]["rev"], v["rev"]);
        // The content not chosen: a version of the first, which gives it back.
        let versions = lib.replaced(&op, Some(p1.as_str()))["versions"].clone();
        assert_eq!(versions.as_array().unwrap().len(), 1);
        let kept = &versions[0];
        assert_eq!(
            (&kept["what"], &kept["was"]["name"], &kept["was"]["set"]),
            (&json!("entry"), &json!("Mine"), &json!(s))
        );
        let back = lib
            .replaced_restore(&op, kept["id"].as_str().unwrap(), Rev::default(), None)
            .unwrap();
        assert_eq!(
            (id_of(&back), &back["name"], &back["data"]),
            (p1.clone(), &json!("Mine"), &json!({"mine": "Mine"}))
        );
        let versions = lib.replaced(&op, Some(p1.as_str()))["versions"].clone();
        assert_eq!(
            versions.as_array().unwrap().len(),
            1,
            "what it replaced, kept"
        );
        assert_eq!(versions[0]["was"]["name"], "Theirs");

        // Mine, named by the first: the second's content under the first's id.
        let p3 = pair(&p1, "Mine again");
        let v = choose(json!({"set": s, "id": p1, "take": "mine"})).unwrap();
        assert_eq!((id_of(&v), &v["name"]), (p1.clone(), &json!("Mine again")));
        assert!(!lib.index.lock_ok().sets[&s].entries.contains_key(&p3));
        // Two beside the first: the one to choose named.
        let (q1, q2) = (pair(&p1, "x"), pair(&p1, "y"));
        let e = choose(json!({"set": s, "id": p1, "take": "mine"})).unwrap_err();
        assert!(e.contains("more than one"), "{e}");
        let v = choose(json!({"set": s, "id": q2, "take": "mine"})).unwrap();
        assert_eq!(v["name"], "y");
        // (The other pairing ended with the change of the first.)
        assert_eq!(lib.index.lock_ok().sets[&s].entries[&q1].conflict_of, None);

        // "first" and "second" are the words too. The second says whose change made it,
        // with that campus's name once known; one without that knowledge says nothing.
        const NORTH: &str = "00000000000000c1";
        let r1 = mk("Second", json!({"second": true}));
        {
            let mut ix = lib.index.lock_ok();
            ix.campus_names.insert(NORTH.to_owned(), json!("North"));
            let x = ix.sets.get_mut(&s).unwrap();
            let e = x.entries.get_mut(&r1).unwrap();
            e.conflict_of = Some(p1.clone());
            e.conflict_by = Some(NORTH.to_owned());
            let rev = ix.set_raise(&s);
            ix.set_tell_entries(&s, rev, std::slice::from_ref(&r1), &[], &[]);
        }
        let listed = |e: &str| -> Value {
            one(&lib, &op, &s)["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["id"] == e)
                .cloned()
                .unwrap()
        };
        // (`at`: when that campus made its change, the second's own `changed`.)
        let at = listed(&r1)["changed"].clone();
        assert!(at.as_u64().is_some_and(|t| t > 0), "{at}");
        let by = json!({"campus": NORTH, "name": "North", "at": at});
        assert_eq!(listed(&r1)["conflict_by"], by);
        assert!(listed(&p1).get("conflict_by").is_none());
        assert!(listed(&p1)["changed"].as_u64().is_some());
        assert!(listed(&lone).get("conflict_by").is_none());
        let last = told(&lib, &s).last().unwrap().clone();
        assert_eq!(last["conflicts"][0]["conflict_by"], by);
        lib.index.lock_ok().campus_names.clear();
        assert_eq!(
            listed(&r1)["conflict_by"],
            json!({"campus": NORTH, "name": null, "at": at})
        );
        let v = choose(json!({"set": s, "id": r1, "take": "second"})).unwrap();
        assert_eq!((id_of(&v), &v["name"]), (p1.clone(), &json!("Second")));
        assert!(v.get("conflict_by").is_none());
        // (A choice is no change of what is kept: its time stays.)
        assert_eq!(v["changed"], at);
        let r2 = pair(&p1, "Another");
        assert!(listed(&r2).get("conflict_by").is_none());
        let v = choose(json!({"set": s, "id": r2, "take": "first"})).unwrap();
        assert_eq!((id_of(&v), &v["name"]), (p1.clone(), &json!("Second")));
        assert!(!lib.index.lock_ok().sets[&s].entries.contains_key(&r2));
        lib.close().unwrap();
    }

    /// Every set event names its set, its new `rev` and its place; a change of more than
    /// [`MAX_SET_EVENT_IDS`] ids comes as several events, all but the last with `"more":
    /// true`. `set_changes` gives the sets' events after a place (of one set when named),
    /// or says to read the sets again when that place is older than what is kept, past
    /// the newest, or from before the library opened.
    #[test]
    fn set_events_are_split_and_caught_up() {
        let base = idn_common::testing::TempDir::new("lib-sets-feed");
        let (lib, _, dir) = library(&base);
        let op = who("operator", "ann");
        let s = make(&lib, &op, json!({"name": "Big"}));
        let other = make(&lib, &op, json!({"name": "Other"}));
        let since = lib.index.lock_ok().seq();
        let n = MAX_SET_EVENT_IDS + 500;
        let made: Vec<String> = {
            let mut ix = lib.index.lock_ok();
            let x = ix.sets.get_mut(&s).unwrap();
            let made: Vec<String> = (0..n)
                .map(|i| format!("{:016x}", 0xe000_0000u64 + i as u64))
                .collect();
            for id in &made {
                x.entries.insert(
                    id.clone(),
                    SetEntry {
                        id: id.clone(),
                        kind: "show".into(),
                        name: "x".into(),
                        rev: 1,
                        ..Default::default()
                    },
                );
            }
            x.settle();
            made
        };
        let v = ask(
            &lib,
            &op,
            kinds::SET_ENTRY_DELETE,
            json!({"set": s, "ids": made}),
        )
        .unwrap();
        assert_eq!(strs(&v["deleted"]).len(), n);
        let changes = |since: u64, set: Option<&str>| {
            ask(
                &lib,
                &op,
                kinds::SET_CHANGES,
                json!({"since": since, "set": set}),
            )
            .unwrap()
        };
        let c = changes(since, Some(s.as_str()));
        let ev = c["events"].as_array().unwrap();
        assert_eq!(ev.len(), 2, "{c}");
        assert_eq!(
            (strs(&ev[0]["removed"]).len(), &ev[0]["more"]),
            (MAX_SET_EVENT_IDS, &json!(true))
        );
        assert_eq!(
            (strs(&ev[1]["removed"]).len(), &ev[1]["more"]),
            (500, &json!(false))
        );
        let rev = one(&lib, &op, &s)["rev"].clone();
        for e in ev {
            assert_eq!(
                (&e["kind"], &e["set"], &e["rev"], &e["what"]),
                (&json!("set_changed"), &json!(s), &rev, &json!("entries"))
            );
        }
        let seq = |e: &Value| e["seq"].as_u64().unwrap();
        assert_eq!(seq(&ev[1]), seq(&ev[0]) + 1);
        // (The feed's count as it is now: other kinds of change count too.)
        assert!(seq(&c) >= seq(&ev[1]));
        // Another set's change: only when no set is named.
        ask(
            &lib,
            &op,
            kinds::SET_CHANGE,
            json!({"id": other, "name": "Renamed"}),
        )
        .unwrap();
        let c2 = changes(seq(&c), None);
        let ev2 = c2["events"].as_array().unwrap();
        assert_eq!(
            (ev2.len(), &ev2[0]["set"], &ev2[0]["what"]),
            (1, &json!(other), &json!("renamed"))
        );
        assert!(
            changes(seq(&c), Some(s.as_str()))["events"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        // Past the newest: read again.
        assert_eq!(changes(seq(&c2) + 5, None)["reset"], true);
        // Older than what is kept: read again; what is kept still given.
        {
            let mut ix = lib.index.lock_ok();
            for _ in 0..=index::SET_EVENTS_KEPT {
                ix.tell(
                    "set_changed",
                    &other,
                    Some(json!({"what": "order", "rev": 2})),
                );
            }
        }
        assert_eq!(changes(since, None)["reset"], true);
        let now = lib.index.lock_ok().seq();
        let c3 = changes(now - 10, None);
        // (The count is the whole feed's: another event of the library meanwhile takes
        // one of the ten.)
        let n = c3["events"].as_array().unwrap().len();
        assert!((9..=10).contains(&n), "{n}");
        assert!(c3.get("reset").is_none());
        // Not kept through a close and an open: from before it, read again; from then on
        // as before.
        lib.close().unwrap();
        let lib = LibraryServer::open(&dir, "Sets").unwrap();
        let changes =
            |since: u64| ask(&lib, &op, kinds::SET_CHANGES, json!({ "since": since })).unwrap();
        let now = lib.index.lock_ok().seq();
        assert_eq!(changes(now.saturating_sub(1))["reset"], true);
        let c = changes(now);
        assert!(c["events"].as_array().unwrap().is_empty() && c.get("reset").is_none());
        ask(
            &lib,
            &op,
            kinds::SET_CHANGE,
            json!({"id": other, "name": "Again"}),
        )
        .unwrap();
        assert_eq!(changes(now)["events"].as_array().unwrap().len(), 1);
        lib.close().unwrap();
    }
}
