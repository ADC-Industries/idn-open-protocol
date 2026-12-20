//! Sets as answered (rights, JSON, the sets and entries asked for) and what changes tell.

use super::*;

impl Index {
    /// Set `id`'s top-level set (itself when at the top).
    pub(super) fn set_top<'a>(&'a self, id: &'a str) -> &'a str {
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
    pub(super) fn set_rights(&self, id: &str) -> Option<&Rights> {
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
    pub(super) fn set_branch_levels(&self, id: &str) -> Vec<(String, usize)> {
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
    pub(super) fn set_branch(&self, id: &str) -> Vec<String> {
        self.set_branch_levels(id)
            .into_iter()
            .map(|(s, _)| s)
            .collect()
    }

    /// How many levels the branch from set `id` holds (it alone: 1).
    pub(super) fn set_height(&self, id: &str) -> usize {
        self.set_branch_levels(id)
            .iter()
            .map(|(_, l)| *l)
            .max()
            .unwrap_or(1)
    }

    /// Whether item `id` is listed in sets now: a live item not attached to another.
    pub(super) fn set_shows(&self, id: &str) -> bool {
        self.items.get(id).is_some_and(|e| e.attached_to.is_none())
    }

    /// A set's items as answered now: each through its aliases, once, only items listed
    /// in sets now ([`set_shows`](Self::set_shows)).
    pub(super) fn set_items_now(&self, items: &[String]) -> Vec<String> {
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
    pub(super) fn set_items_kept(&self, items: &[String]) -> Vec<String> {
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
    pub(super) fn set_head_json(&self, s: &Set) -> Value {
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
    pub(super) fn set_brief_json(&self, s: &Set) -> Value {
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
    pub(super) fn entry_json_in(&self, e: &SetEntry, folder: &str) -> Value {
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
    pub(super) fn layout_now(&self, s: &Set) -> Value {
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
    pub(super) fn layout_shows(&self, s: &Set, x: &str) -> bool {
        s.entries.contains_key(x) || s.folders.contains_key(x) || self.set_shows(self.resolve(x))
    }

    /// Set `s` as answered, with only the entries of `kinds` when given (and
    /// `"entries_all"`, how many it has).
    pub(super) fn set_json_of(&self, s: &Set, kinds: Option<&[String]>) -> Value {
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
    pub(super) fn sets_answer(&self, who: &Caller, v: &Value) -> Result<Value, String> {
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
    pub(super) fn set_to_change(&self, who: &Caller, v: &Value, id: &str) -> Result<&Set, String> {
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
    pub(super) fn set_to_hold(&self, who: &Caller, v: &Value, id: &str) -> Result<(), String> {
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
    pub(super) fn set_siblings(&mut self, parent: Option<&str>) -> Option<&mut Vec<String>> {
        match parent {
            None => Some(&mut self.top_sets),
            Some(p) => self.sets.edit(p).map(|(s, _)| &mut s.children),
        }
    }

    /// Where among the sets under `parent` place `at` (as `who` sees them) is.
    pub(super) fn set_place(&self, who: &Caller, parent: Option<&str>, at: Option<u64>) -> usize {
        match parent {
            None => place(&self.top_sets, at, |x| self.may_see_set(who, x)),
            Some(p) => self
                .sets
                .get(p)
                .map_or(0, |s| place(&s.children, at, |_| true)),
        }
    }

    /// Set `id`'s `rev` raised by one: the new one (0: no such set).
    pub(super) fn set_raise(&mut self, id: &str) -> u64 {
        self.sets.edit(id).map_or(0, |(s, _)| {
            s.rev += 1;
            s.rev
        })
    }

    /// Tells set `id`'s change `what` (at revision `rev`) on the feed, with `more`'s
    /// fields.
    pub(super) fn set_tell(&mut self, id: &str, rev: u64, what: &str, more: Value) {
        let mut d = json!({"what": what, "rev": rev});
        if let Value::Object(m) = more {
            for (k, x) in m {
                d[k.as_str()] = x;
            }
        }
        self.note_with("set_changed", id, Some(d));
    }

    /// Set `id`'s child sets changed: its `rev` raised, told as `order`.
    pub(super) fn set_children_changed(&mut self, id: &str) {
        let rev = self.set_raise(id);
        if rev == 0 {
            return;
        }
        let children = self.sets[id].children.clone();
        self.set_tell(id, rev, "order", json!({ "children": children }));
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
    pub(super) fn set_tell_parts(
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

    /// `set_entries {set, kinds?, folder?}` → `{"entries"}`: set `set`'s entries in layout
    /// order (of `kinds` only, when given; `folder`: only those directly in it, "" the
    /// top). `set_entries {ids}` → [`set_entries_by_id`](Self::set_entries_by_id).
    pub(super) fn set_entries_answer(&self, who: &Caller, v: &Value) -> Result<Value, String> {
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
    pub(super) fn set_entries_by_id(&self, who: &Caller, v: &Value) -> Result<Value, String> {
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

    /// `set_changes {since, set?}` → `{"events": [..], "seq"}`: the sets' events after
    /// place `since` that `who` may see (of set `set` only, when given), as the feed tells
    /// them; or `{"reset": true, "seq"}` when some after it are no longer kept
    /// ([`Index::set_changes`]): read the sets again then.
    pub(super) fn set_changes_answer(&self, who: &Caller, v: &Value) -> Result<Value, String> {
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
}
