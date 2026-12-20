//! A set's entries, folders and layout: made, changed, deleted, moved, chosen, given back.

use super::*;

impl Index {
    /// The item request `v`'s `item` names, as it is now (`null`: none): one in the
    /// library now.
    pub(super) fn entry_item_of(&self, v: &Value) -> Result<Option<String>, String> {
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
    pub(super) fn set_entry_change(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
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
    pub(super) fn set_folder_make(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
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
    pub(super) fn set_folder_change(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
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
    pub(super) fn set_folder_delete(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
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
    pub(super) fn set_layout(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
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
}
