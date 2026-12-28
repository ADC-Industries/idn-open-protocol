//! Sets made, changed, deleted and given back: their names, places, rights and media items.

use super::*;

impl Index {
    /// `set_make {name, parent?, holder?, rights?, at?}` → the set.
    pub(super) fn set_make(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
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
                return Err(LIBRARY_VIEWER.into());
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
    pub(super) fn set_change(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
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
                    return Err(LIBRARY_VIEWER.into());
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
    pub(super) fn set_items(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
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
    pub(super) fn set_items_put(
        &mut self,
        id: &str,
        now: Vec<String>,
        folder: &str,
        added: &[String],
    ) {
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

    /// Set `v["id"]` as it is now kept (by `by`) as the version request `v` replaces, when
    /// it overwrites a newer revision than it saw ([`Rev::overwrites`]): the version's id.
    pub(super) fn keep_set_overwritten(&mut self, v: &Value, by: &str) -> Option<String> {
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
    /// the sets under it move up into its place (`with_children`: deleted with it). What is
    /// deleted is kept as a version ([`keep_deleted_set`](Self::keep_deleted_set)).
    pub(super) fn set_delete(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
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
        let under = with_children.then(|| &branch[1..]);
        self.keep_deleted_set(who, &s, into.as_deref(), rights.as_ref(), under);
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
            let told = json!({"what": "deleted", "rev": rev});
            self.tell_to("set_changed", d, Some(told), rights.clone());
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
