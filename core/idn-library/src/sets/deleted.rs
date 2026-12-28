//! Deleted sets, folders of a set and entries kept as versions for the trash's days
//! ([`Replaced::deleted`]), and given back where they were.
//!
//! What is kept (`was` of the version), by what was deleted:
//! - `set`: the set as kept, `"parent"` the set it was under, `"place"` its place there,
//!   `"rights_held"` the rights that held for it (its top-level set's), and `"branch"` the sets
//!   under it when they were deleted with it (without: they moved up, and are its `children`);
//! - `entries`: `{"set", "entries": [entry + "folder" + "place"]}`, in the order of their lists;
//! - `folder`: `{"set", "id", "name", "folder", "place", "folders", "layout"}`, and with its
//!   contents `"entries"` and `"items"` (its media items); without, what its list names moved up.
//!
//! A place is `{"after", "at"}`: the id it followed (`null`: it was the first), and how many
//! were before it.

use super::*;

/// The place of the thing at `pos` of `list` as kept.
fn place_of(list: &[String], pos: usize) -> Value {
    let after = pos.checked_sub(1).and_then(|p| list.get(p));
    json!({"after": after, "at": pos})
}

/// Where in `list` what had place `kept` ([`place_of`]) goes: after the one it followed; when
/// that isn't there any more, as many from the start as it was.
fn place_again(list: &[String], kept: &Value) -> usize {
    let at = usize::try_from(kept["at"].as_u64().unwrap_or(u64::MAX)).unwrap_or(usize::MAX);
    match kept["after"].as_str() {
        None if at == 0 => 0,
        after => after
            .and_then(|a| list.iter().position(|x| x == a))
            .map_or(at.min(list.len()), |p| p + 1),
    }
}

/// `name`, or the next free "NAME (2)" when `taken` (lower case) has it.
fn free_set_name(name: &str, taken: &HashSet<String>) -> String {
    let mut now = name.to_owned();
    let mut n = 2;
    while taken.contains(&now.to_lowercase()) {
        let tail = format!(" ({n})");
        let head: String = name
            .chars()
            .take(MAX_SET_NAME.saturating_sub(tail.chars().count()))
            .collect();
        now = format!("{head}{tail}");
        n += 1;
    }
    now
}

/// The records of list `k` of a version, read by `read`.
fn kept<T>(r: &Replaced, k: &str, read: impl Fn(&Value) -> Option<T>) -> Vec<T> {
    let all = r.was[k].as_array();
    all.into_iter().flatten().filter_map(read).collect()
}

impl Index {
    /// Whether `who` sees deleted set version `r`: by the rights that held for it.
    pub(crate) fn deleted_set_seen(&self, who: &Caller, r: &Replaced) -> bool {
        who.admin()
            || Rights::from_json(&r.was["rights_held"])
                .is_none_or(|x| listed(&x.see, who) || listed(&x.edit, who))
    }

    /// Set `s`, about to be deleted by `who`, kept as a version: under `into` (`None`: at the
    /// top) with the rights `rights` holding for it; `branch`: the sets under it, parents before
    /// children, when they are deleted with it.
    pub(super) fn keep_deleted_set(
        &mut self,
        who: &Caller,
        s: &Set,
        into: Option<&str>,
        rights: Option<&Rights>,
        branch: Option<&[String]>,
    ) {
        let list = match into {
            Some(p) => self.sets.get(p).map_or(&[][..], |p| p.children.as_slice()),
            None => self.top_sets.as_slice(),
        };
        let pos = list.iter().position(|x| *x == s.id).unwrap_or(list.len());
        let mut was = s.to_json();
        was["place"] = place_of(list, pos);
        was["deleted"] = json!(true);
        was["parent"] = json!(into);
        was["rights_held"] = rights.map_or(Value::Null, Rights::to_json);
        if let Some(b) = branch {
            let under = b.iter().filter_map(|b| self.sets.get(b));
            was["branch"] = under.map(Set::to_json).collect();
        }
        self.keep_replaced("set", &s.id, was, &who.label());
    }

    /// Entries `ids` of set `s`, about to be deleted by `who`, kept as one version.
    pub(super) fn keep_deleted_entries(&mut self, who: &Caller, sid: &str, ids: &[String]) {
        let Some(s) = self.sets.get(sid) else {
            return;
        };
        let gone: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut entries = Vec::with_capacity(ids.len());
        for (folder, list) in &s.layout {
            for (pos, id) in list.iter().enumerate() {
                if let Some(e) = s.entries.get(id).filter(|_| gone.contains(id.as_str())) {
                    let mut v = e.to_json();
                    v["folder"] = json!(folder);
                    v["place"] = place_of(list, pos);
                    entries.push(v);
                }
            }
        }
        let was = json!({"set": sid, "deleted": true, "entries": entries});
        self.keep_replaced("entries", sid, was, &who.label());
    }

    /// Folder `id` of set `sid`, about to be deleted by `who`, kept as a version;
    /// `with_contents`: with the folders, entries and media items in it.
    pub(super) fn keep_deleted_folder(
        &mut self,
        who: &Caller,
        sid: &str,
        id: &str,
        with_contents: bool,
    ) {
        let Some(s) = self.sets.get(sid) else {
            return;
        };
        let Some(f) = s.folders.get(id) else {
            return;
        };
        let into = s.list_of(id).unwrap_or("");
        let list = s.layout.get(into).map_or(&[][..], Vec::as_slice);
        let pos = list.iter().position(|x| x == id).unwrap_or(list.len());
        let mut was = json!({"set": sid, "deleted": true, "id": id, "name": f.name,
            "folder": into, "place": place_of(list, pos)});
        let branch: Vec<String> = if with_contents {
            s.folder_branch(id).into_iter().map(|(f, _)| f).collect()
        } else {
            vec![id.to_owned()]
        };
        let lists: BTreeMap<&String, &Vec<String>> = branch
            .iter()
            .filter_map(|f| s.layout.get_key_value(f))
            .collect();
        was["folders"] = branch
            .iter()
            .filter_map(|f| s.folders.get(f))
            .map(SetFolder::to_json)
            .collect();
        if with_contents {
            let held = || lists.values().flat_map(|l| l.iter());
            was["entries"] = held()
                .filter_map(|x| s.entries.get(x))
                .map(SetEntry::to_json)
                .collect();
            was["items"] = held()
                .filter(|x| !s.entries.contains_key(*x) && !s.folders.contains_key(*x))
                .map(|x| json!(x))
                .collect();
        }
        was["layout"] = json!(lists);
        self.keep_replaced("folder", sid, was, &who.label());
    }

    /// Deleted version `r` ([`Replaced::deleted`]) given back by `who` (`holder`: the owner
    /// the request names): the set, or the set's entries or folder, as each function here says.
    /// What is there now is left as it is. The set (`set`, `folder`) or `{"set", "entries"}` now.
    pub(crate) fn deleted_put_back(
        &mut self,
        who: &Caller,
        r: &Replaced,
        holder: Option<&str>,
    ) -> Result<Value, String> {
        let ask = json!({ "holder": holder });
        match r.what.as_str() {
            "set" => self.set_bring_back(who, r, &ask),
            "entries" => self.entries_bring_back(who, r, &ask),
            "folder" => self.folder_bring_back(who, r, &ask),
            _ => Err("the version can't be read".into()),
        }
    }

    /// The set of version `r`, with the sets under it that were deleted with it, back where it
    /// was, with its id (another when that is used again), items (those still here or in the
    /// trash), entries, folders and holder. Under the set it was in, or at the top with the
    /// rights that held for it when that set is gone or it would be too deep there; as "NAME
    /// (2)" when a set beside it has its name by now. The sets that moved up when it was deleted
    /// go under it again, those still where that put them. Told as `made` with `"restored":
    /// true`.
    fn set_bring_back(&mut self, who: &Caller, r: &Replaced, ask: &Value) -> Result<Value, String> {
        let root = Set::from_json(&r.was).ok_or("the version can't be read")?;
        let under = kept(r, "branch", Set::from_json);
        let held = Rights::from_json(&r.was["rights_held"]);
        let may = who.admin()
            || match &held {
                None => who.role != "viewer",
                Some(x) => listed(&x.edit, who),
            };
        if !may {
            return Err(not_theirs(who, &root));
        }
        for s in std::iter::once(&root).chain(&under) {
            owner_ok(s, who, ask)?;
        }
        if self.sets.len() + 1 + under.len() > MAX_SETS {
            return Err(format!("at most {MAX_SETS} sets"));
        }
        let moved_up: Vec<String> = if r.was["branch"].is_array() {
            Vec::new()
        } else {
            let still = |c: &&String| {
                self.sets.get(*c).is_some_and(|x| {
                    x.parent == root.parent
                        && owner_ok(x, who, ask).is_ok()
                        && self.may_edit_set(who, c)
                        && self.set_height(c) < MAX_SET_DEPTH
                })
            };
            root.children.iter().filter(still).cloned().collect()
        };
        // How many levels it takes (parents come before children).
        let mut level: HashMap<&str, usize> = HashMap::from([(root.id.as_str(), 1)]);
        for s in &under {
            let up = s.parent.as_deref().and_then(|p| level.get(p));
            let l = up.copied().unwrap_or(1) + 1;
            level.insert(&s.id, l);
        }
        let height = moved_up
            .iter()
            .map(|c| 1 + self.set_height(c))
            .chain(level.values().copied())
            .max()
            .unwrap_or(1);
        let into = root
            .parent
            .clone()
            .filter(|p| self.sets.contains_key(p) && self.set_depth(p) + height <= MAX_SET_DEPTH);
        if let Some(p) = &into {
            self.set_to_hold(who, ask, p)?;
        }
        // (Checked: from here on it is done.)
        let mut ids: HashMap<String, String> = HashMap::new();
        for s in std::iter::once(&root).chain(&under) {
            let id = if self.sets.contains_key(&s.id) {
                new_set_id(self)
            } else {
                s.id.clone()
            };
            ids.insert(s.id.clone(), id);
        }
        let id = ids[&root.id].clone();
        let back: HashSet<&String> = moved_up.iter().collect();
        let mut beside = Vec::new();
        if let Some(list) = self.set_siblings(into.as_deref()) {
            list.retain(|x| !back.contains(x));
            let at = place_again(list, &r.was["place"]);
            beside.clone_from(list);
            list.insert(at, id.clone());
        }
        let names: HashSet<String> = beside
            .iter()
            .filter_map(|b| Some(self.sets.get(b)?.name.to_lowercase()))
            .collect();
        let mut made = Vec::new();
        for mut s in std::iter::once(root).chain(under) {
            let new = ids[&s.id].clone();
            if new == id {
                s.name = free_set_name(&s.name, &names);
                s.parent.clone_from(&into);
                s.rights = held.clone().filter(|_| into.is_none());
            } else {
                let up = s.parent.as_ref().and_then(|p| ids.get(p));
                s.parent = Some(up.unwrap_or(&id).clone());
            }
            s.children = if new == id && !moved_up.is_empty() {
                moved_up.clone()
            } else {
                s.children
                    .iter()
                    .filter_map(|c| ids.get(c))
                    .cloned()
                    .collect()
            };
            // (Past the one its delete was told with.)
            s.rev += 2;
            s.id.clone_from(&new);
            let items = self.set_items_kept(&s.items);
            made.push((new.clone(), s.rev, s.parent.clone()));
            self.sets.insert(new.clone(), s);
            self.set_items_put(&new, items, "", &[]);
        }
        for (s, rev, parent) in made {
            self.set_tell(&s, rev, "made", json!({"parent": parent, "restored": true}));
        }
        for c in &moved_up {
            if let Some((x, _)) = self.sets.edit(c) {
                x.parent = Some(id.clone());
                x.rights = None;
            }
            let rev = self.set_raise(c);
            self.set_tell(c, rev, "moved", json!({ "parent": id }));
        }
        if let Some(p) = &into {
            self.set_children_changed(p);
        }
        Ok(self.set_json(&self.sets[&id]))
    }

    /// The entries of version `r` back in their set, with their ids, each in the folder it was
    /// in (the set's top when that is gone) after the one it followed. One that is in the set
    /// again already is left as it is there. Told as `entries` `added`.
    fn entries_bring_back(
        &mut self,
        who: &Caller,
        r: &Replaced,
        ask: &Value,
    ) -> Result<Value, String> {
        let sid = r.of.clone();
        self.set_still_there(&sid)?;
        let s = self.set_to_edit(who, ask, &sid)?;
        let mut x = s.clone();
        let mut added = Vec::new();
        for v in r.was["entries"].as_array().into_iter().flatten() {
            let Some(e) = SetEntry::from_json(v).filter(|e| !holds(&x, &e.id)) else {
                continue;
            };
            let folder = v["folder"].as_str().unwrap_or("");
            let folder = if x.folders.contains_key(folder) {
                folder
            } else {
                ""
            };
            let list = x.layout.entry(folder.to_owned()).or_default();
            let at = place_again(list, &v["place"]);
            list.insert(at, e.id.clone());
            added.push(e.id.clone());
            x.entries.insert(e.id.clone(), back_again(e));
        }
        if added.is_empty() {
            return Err("they are in the set already".into());
        }
        if x.items.len() + x.entries.len() > MAX_SET_ITEMS {
            return Err(too_many_in_set());
        }
        self.set_brought(who, ask, &sid, x, &added, &[], &[]);
        let s = &self.sets[&sid];
        let entries: Vec<Value> = added
            .iter()
            .map(|e| self.entry_in(s, &s.entries[e]))
            .collect();
        Ok(json!({"set": sid, "entries": entries}))
    }

    /// The folder of version `r` back in its set: in the folder it was in (the set's top when
    /// that is gone, or it would be too deep there) after the one it followed, with the folders,
    /// entries and media items deleted with it (those not in the set again already; items still
    /// here or in the trash), or with what moved up when it was deleted alone, as far as it is
    /// still where that put it. Told as `layout`, `entries` and `items`.
    fn folder_bring_back(
        &mut self,
        who: &Caller,
        r: &Replaced,
        ask: &Value,
    ) -> Result<Value, String> {
        let sid = r.of.clone();
        self.set_still_there(&sid)?;
        let s = self.set_to_edit(who, ask, &sid)?;
        let id = r.was["id"].as_str().unwrap_or("").to_owned();
        let mut x = s.clone();
        let folders: Vec<SetFolder> = kept(r, "folders", SetFolder::from_json)
            .into_iter()
            .filter(|f| !holds(&x, &f.id))
            .collect();
        if !folders.iter().any(|f| f.id == id) {
            return Err("the folder is in the set already".into());
        }
        if x.folders.len() + folders.len() > MAX_SET_FOLDERS {
            return Err(format!("at most {MAX_SET_FOLDERS} folders in a set"));
        }
        let new_folders: Vec<String> = folders.iter().map(|f| f.id.clone()).collect();
        let mut added = Vec::new();
        for e in kept(r, "entries", SetEntry::from_json) {
            if !holds(&x, &e.id) {
                added.push(e.id.clone());
                x.entries.insert(e.id.clone(), back_again(e));
            }
        }
        let items: Vec<String> = self
            .set_items_kept(&kept(r, "items", |i| i.as_str().map(str::to_owned)))
            .into_iter()
            .filter(|i| !holds(&x, i))
            .collect();
        x.items.extend(items.iter().cloned());
        if x.items.len() + x.entries.len() > MAX_SET_ITEMS {
            return Err(too_many_in_set());
        }
        x.folders
            .extend(folders.into_iter().map(|f| (f.id.clone(), f)));
        let into = r.was["folder"].as_str().unwrap_or("");
        let into = if s.folders.contains_key(into) {
            into
        } else {
            ""
        };
        // What each of its lists holds now: what came back with it, and what moved up from it.
        let alone = !r.was["entries"].is_array();
        let came: HashSet<&String> = new_folders.iter().chain(&added).chain(&items).collect();
        let mut lists: Vec<(String, Vec<String>)> = Vec::new();
        for f in &new_folders {
            let was = r.was["layout"][f.as_str()].as_array();
            let list = was
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|i| self.resolve(i).to_owned())
                .filter(|i| {
                    let up = |i: &String| s.layout.get(into).is_some_and(|l| l.contains(i));
                    came.contains(i) || (alone && up(i))
                })
                .collect();
            lists.push((f.clone(), list));
        }
        let taken: HashSet<&String> = lists.iter().flat_map(|(_, l)| l).collect();
        if let Some(l) = x.layout.get_mut(into) {
            l.retain(|i| !taken.contains(i));
        }
        x.layout.extend(lists.iter().cloned());
        let height = |x: &Set| x.folder_branch(&id).iter().map(|(_, l)| *l).max();
        let deep = x.folder_depth(into) + height(&x).unwrap_or(1) > MAX_SET_FOLDER_DEPTH;
        let into = if deep { "" } else { into };
        let l = x.layout.entry(into.to_owned()).or_default();
        let at = place_again(l, &r.was["place"]);
        l.insert(at, id);
        self.set_brought(who, ask, &sid, x, &added, &new_folders, &items);
        Ok(self.set_json(&self.sets[&sid]))
    }

    /// Refused when set `id` is gone: what was in it is given back once it is there.
    fn set_still_there(&self, id: &str) -> Result<(), String> {
        if self.sets.contains_key(id) {
            Ok(())
        } else {
            Err("the set is no longer in the library: put it back first".into())
        }
    }

    /// Set `sid` as `x` from now on, whose entries `entries`, folders `folders` and media items
    /// `items` came back, in its lists already: settled, stamped, its `rev` raised, and told.
    #[allow(clippy::too_many_arguments)]
    fn set_brought(
        &mut self,
        who: &Caller,
        ask: &Value,
        sid: &str,
        mut x: Set,
        entries: &[String],
        folders: &[String],
        items: &[String],
    ) {
        x.items_follow_layout();
        x.settle();
        let t = stamp_layout(&mut x, who, ask);
        let was = self.sets.get(sid).map(|s| s.layout.clone());
        let mut told = LayoutTold::from(x.stamp_since(&was.unwrap_or_default(), t));
        told.folders_added = folders.to_vec();
        self.sets.insert(sid.to_owned(), x);
        self.sets.mark_settled(sid);
        let rev = self.set_raise(sid);
        if !folders.is_empty() {
            self.set_tell_layout(sid, rev, told);
        }
        if !entries.is_empty() {
            self.set_tell_entries(sid, rev, entries, &[], &[]);
        }
        if !items.is_empty() {
            self.set_tell(sid, rev, "items", json!({"added": items, "removed": []}));
        }
    }
}

/// Whether set `x` has `id`, as an entry, a folder or a media item.
fn holds(x: &Set, id: &str) -> bool {
    x.entries.contains_key(id) || x.folders.contains_key(id) || x.items.iter().any(|i| i == id)
}

/// Entry `e` as it comes back: a change of it made now.
fn back_again(mut e: SetEntry) -> SetEntry {
    e.rev += 1;
    e.changed = idn_common::epoch::millis();
    e
}
