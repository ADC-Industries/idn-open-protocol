//! Sets (idn-extensions.md §E.12.11): named, ordered lists of items in a tree (one parent
//! each), kept in the library's index ([`crate::index::Set`]). No file is copied or moved
//! by being in a set; an item may be in any number. Requests: `sets`, `set_make`,
//! `set_change`, `set_items`, `set_delete` ([`crate::kinds`]); changes on the feed as
//! `set_changed`.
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
//! `rights`, `holder`, `restored`, `deleted`. A set whose child sets changed (one made,
//! moved in or out, reordered, deleted) is told as `order` with its `children`; a set
//! whose items only changed order as `order` with the items' `order`; `items` carries the
//! ids `added` and `removed`; `restored`: given back what a version had
//! ([`crate::merge`]). A change carrying an older `rev` is refused as changed elsewhere
//! (with the set as it is now), unless sent with `"overwrite": true`: the set as it was is
//! kept as a version then.

use crate::index::{self, Index, MAX_SET_DEPTH, MAX_SET_ITEMS, MAX_SETS, Replaced, Rights, Set};
use crate::merge::Rev;
use crate::server::{Caller, LibraryServer};
use crate::{Library, kinds};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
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
        kinds::SETS | kinds::SET_MAKE | kinds::SET_CHANGE | kinds::SET_ITEMS | kinds::SET_DELETE
    ) {
        return None;
    }
    let mut ix = lib.index.lock_ok();
    let r = match kind {
        kinds::SETS => return Some(ix.sets_answer(who, v)),
        kinds::SET_MAKE => ix.set_make(who, v),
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

    /// Set `s` as answered: its items as they are now.
    pub(crate) fn set_json(&self, s: &Set) -> Value {
        let mut v = s.to_json();
        v["items"] = json!(self.set_items_now(&s.items));
        v
    }

    /// `sets {}`: every set `who` may see, parents before children, and the top-level
    /// ones in order; `sets {"id"}`: that set.
    fn sets_answer(&self, who: &Caller, v: &Value) -> Result<Value, String> {
        if let Some(id) = v["id"].as_str() {
            return self
                .sets
                .get(id)
                .filter(|_| self.may_see_set(who, id))
                .map(|s| self.set_json(s))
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
            .map(|s| self.set_json(s))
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
        let s = self
            .sets
            .get(id)
            .filter(|_| self.may_see_set(who, id))
            .ok_or(NO_SUCH_SET)?;
        if !self.may_edit_set(who, id) {
            return Err(format!("not allowed to change set {:?}", s.name));
        }
        owner_ok(s, who, v)?;
        if !index::rev_ok(v, s.rev) {
            return Err(index::changed_elsewhere(&self.set_json(s)));
        }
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
        self.sets.insert(
            id.clone(),
            Set {
                id: id.clone(),
                name,
                parent: parent.clone(),
                holder,
                items: Vec::new(),
                children: Vec::new(),
                rights,
                rev: 1,
            },
        );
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

    /// `set_items {id, holder?, rev?, how, ids, at?}` → the set.
    fn set_items(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let id = v["id"].as_str().unwrap_or("").to_owned();
        let stored = self.set_to_change(who, v, &id)?.items.clone();
        let how = v["how"].as_str().unwrap_or("");
        if !matches!(how, "set" | "add" | "remove" | "move") {
            return Err("how: set, add, remove or move".into());
        }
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
        if now.len() > MAX_SET_ITEMS {
            return Err(format!("at most {MAX_SET_ITEMS} items in a set"));
        }
        if now == was {
            // (Nothing asked changed it; ids no longer known dropped, quietly.)
            if now != stored
                && let Some(x) = self.sets.get_mut(&id)
            {
                x.items = now;
            }
            return Ok(self.set_json(&self.sets[&id]));
        }
        let before: HashSet<&String> = was.iter().collect();
        let after: HashSet<&String> = now.iter().collect();
        let added: Vec<String> = now
            .iter()
            .filter(|x| !before.contains(x))
            .cloned()
            .collect();
        let removed: Vec<String> = was.iter().filter(|x| !after.contains(x)).cloned().collect();
        if let Some(x) = self.sets.get_mut(&id) {
            x.items = now;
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
    /// replaced it) had: its name, items (those still here or in the trash), holder, and
    /// rights while it is a top-level set; not its place in the tree. Refused as any change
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
        if items.len() > MAX_SET_ITEMS {
            return Err(format!("at most {MAX_SET_ITEMS} items in a set"));
        }
        self.keep_replaced("set", &r.of, now.to_json(), by);
        if let Some(x) = self.sets.get_mut(&r.of) {
            if !was.name.is_empty() {
                x.name = was.name;
            }
            x.items = items;
            x.holder = was.holder;
            if now.parent.is_none() {
                x.rights = was.rights;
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
    /// `more`: `{"at", "holder", "rev", "overwrite"}`, each optional.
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
        Ok(v["deleted"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect())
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
}
