//! Items, sets, entries, folders, rights and roots as kept and answered, and a set's layout rules.

use super::*;

impl Entry {
    /// Whether it is listed as local only: a recording, or a file in the library's
    /// exports ([`in_exports`]). Known from its place and kind alone, so a look at the
    /// folder and a reopen keep it.
    pub fn local_only(&self) -> bool {
        self.kind == crate::recording::KIND || in_exports(&self.path)
    }

    /// A new item with id `id` for the file at `path` with `size` and `mtime`, come in now.
    pub fn new(id: String, path: String, size: u64, mtime: u64) -> Entry {
        Entry {
            kind: kind_for(&path),
            id,
            path,
            size,
            mtime,
            added: idn_common::epoch::secs(),
            ..Default::default()
        }
    }

    /// Its data of `holder`, as JSON.
    pub fn data_of(&self, holder: &str) -> Option<Value> {
        self.data
            .get(holder)
            .and_then(|t| serde_json::from_str(t).ok())
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut v = json!({"id": self.id, "path": self.path, "size": self.size, "mtime": self.mtime,
            "sha256": self.sha256, "added": self.added, "title": self.title, "tags": self.tags,
            "kind": self.kind, "rev": self.rev});
        if let Some(a) = &self.attached_to {
            v["attached_to"] = json!(a);
            v["role"] = json!(self.role);
        }
        if !self.data.is_empty() {
            v["data"] = Value::Object(
                self.data
                    .keys()
                    .filter_map(|h| Some((h.clone(), self.data_of(h)?)))
                    .collect(),
            );
        }
        if let Some(f) = &self.font {
            v["font"] = json!({"family": f.family, "style": f.style, "weight": f.weight});
        }
        if self.used > 0 {
            v["used"] = json!(self.used);
        }
        if let Some(a) = &self.archived {
            v["archived"] = a.to_json();
        }
        if let Some(a) = &self.copy {
            v["copy"] = a.to_json();
        }
        if self.pinned {
            v["pinned"] = json!(true);
        }
        if let Some(p) = &self.protected {
            v["protected"] = json!({"by": p.by, "at": p.at});
            if let Some((key, user)) = &p.who {
                v["protected"]["key"] = json!(key);
                v["protected"]["user"] = json!(user);
            }
        }
        if self.unsettled {
            v["unsettled"] = json!(true);
        }
        if self.sha_here {
            v["sha_here"] = json!(true);
        }
        if let Some(x) = &self.ends {
            v["ends"] = json!(x);
        }
        v
    }

    /// As kept (`None`: not one: an id, path, SHA-256 or attachment that isn't one, read
    /// from a file anyone with the share may have written). Fields it doesn't know (ones
    /// older versions wrote) are left out.
    pub(crate) fn from_json(v: &Value) -> Option<Entry> {
        let path = v["path"].as_str().filter(|p| is_safe_path(p))?.to_owned();
        let sha256 = match &v["sha256"] {
            Value::Null => None,
            x => Some(x.as_str().filter(|s| is_sha(s))?.to_owned()),
        };
        let attached_to = match &v["attached_to"] {
            Value::Null => None,
            x => Some(x.as_str().filter(|s| is_id(s))?.to_owned()),
        };
        Some(Entry {
            id: v["id"].as_str().filter(|i| is_id(i))?.to_owned(),
            size: v["size"].as_u64().unwrap_or(0),
            mtime: v["mtime"].as_u64().unwrap_or(0),
            sha256,
            added: v["added"].as_u64().unwrap_or(0),
            title: v["title"].as_str().unwrap_or("").to_owned(),
            tags: strings(&v["tags"]),
            kind: v["kind"]
                .as_str()
                .map_or_else(|| kind_for(&path), str::to_owned),
            attached_to,
            role: v["role"].as_str().unwrap_or("").to_owned(),
            data: v["data"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(h, d)| (h.clone(), d.to_string()))
                .collect(),
            rev: v["rev"].as_u64().unwrap_or(0),
            font: v["font"].as_object().map(|f| FontNames {
                family: f["family"].as_str().unwrap_or("").to_owned(),
                style: f["style"].as_str().unwrap_or("").to_owned(),
                weight: f["weight"].as_u64().unwrap_or(400).min(1000) as u16,
            }),
            used: v["used"].as_u64().unwrap_or(0),
            archived: Archived::from_json(&v["archived"]).map(|mut a| {
                a.files.retain(|f| !f.file.is_empty());
                a
            }),
            // (None in one written before items were kept in both places.)
            copy: Archived::from_json(&v["copy"]).filter(|a| !a.files.is_empty()),
            pinned: v["pinned"] == true,
            protected: v["protected"].as_object().map(|p| Protected {
                by: p.get("by").and_then(Value::as_str).unwrap_or("").to_owned(),
                at: p.get("at").and_then(Value::as_u64).unwrap_or(0),
                who: p
                    .get("key")
                    .and_then(Value::as_str)
                    .filter(|k| !k.is_empty())
                    .zip(p.get("user").and_then(Value::as_str))
                    .map(|(k, u)| (k.to_owned(), u.to_owned())),
            }),
            unsettled: v["unsettled"] == true,
            sha_here: v["sha_here"] == true,
            ends: v["ends"].as_str().filter(|s| is_sha(s)).map(str::to_owned),
            path,
        })
    }
}

impl Archived {
    pub(super) fn to_json(&self) -> Value {
        let mut v = json!({"at": self.at, "key": self.key});
        if !self.files.is_empty() {
            v["files"] = files_json(&self.files);
            v["facts"] = self.facts.clone();
        }
        if !self.small.is_empty() {
            v["small"] = files_json(&self.small);
        }
        if self.from_copy {
            v["from_copy"] = json!(true);
        }
        if !self.verified.is_empty() {
            v["verified"] = json!(self.verified);
        }
        if let Some(d) = &self.disk {
            v["disk"] = json!({"folder": d.folder, "device": d.device});
        }
        v
    }

    /// `None`: not one. (A key with a control character, or none, is not one: read from a
    /// file.)
    pub(super) fn from_json(v: &Value) -> Option<Archived> {
        let key = v["key"]
            .as_str()
            .filter(|k| !k.is_empty() && !k.chars().any(char::is_control))?;
        let mut small = archived_files(&v["small"]);
        small.retain(|f| crate::recording::kept_file(&f.file));
        Some(Archived {
            at: v["at"].as_u64().unwrap_or(0),
            key: key.to_owned(),
            files: archived_files(&v["files"]),
            small,
            facts: v["facts"].clone(),
            from_copy: v["from_copy"] == true,
            verified: v["verified"].as_str().unwrap_or("").to_owned(),
            disk: v["disk"].as_object().map(|d| OnDisk {
                folder: d
                    .get("folder")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                device: d.get("device").and_then(Value::as_u64).unwrap_or(0),
            }),
        })
    }
}

/// Files of an archived item as they are kept.
fn files_json(files: &[ArchivedFile]) -> Value {
    files
        .iter()
        .map(|f| json!({"file": f.file, "size": f.size, "mtime": f.mtime, "sha256": f.sha256}))
        .collect()
}

/// An archived recording's files as kept (of an item's copy: the item's own, its path ""): only
/// those whose path is a plain one inside the recording and whose SHA-256 is one (read from a
/// file anyone with the share may have written: a restore puts each at its path).
fn archived_files(v: &Value) -> Vec<ArchivedFile> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            Some(ArchivedFile {
                file: f["file"]
                    .as_str()
                    .filter(|p| p.is_empty() || crate::safe_name(p))?
                    .to_owned(),
                size: f["size"].as_u64()?,
                mtime: f["mtime"].as_u64().unwrap_or(0),
                sha256: f["sha256"].as_str().filter(|s| is_sha(s))?.to_owned(),
            })
        })
        .collect()
}

/// Whether item record `v` says its file isn't held here (`"away"`, as older versions
/// wrote an item whose bytes were elsewhere): such an item is not taken in
/// ([`Index::take_item`]).
pub(super) fn not_held(v: &Value) -> bool {
    v["away"] == true
}

impl Trashed {
    pub(crate) fn to_json(&self) -> Value {
        let mut v = json!({"entry": self.entry.to_json(), "at": self.at, "by": self.by});
        if let Some(m) = &self.merged {
            v["merged"] = m.clone();
        }
        v
    }

    pub(crate) fn from_json(v: &Value) -> Option<Trashed> {
        Some(Trashed {
            entry: Entry::from_json(&v["entry"])?,
            at: v["at"].as_u64().unwrap_or(0),
            by: v["by"].as_str().unwrap_or("").to_owned(),
            merged: (!v["merged"].is_null()).then(|| v["merged"].clone()),
        })
    }
}

impl Rights {
    pub(crate) fn to_json(&self) -> Value {
        json!({"see": self.see, "edit": self.edit})
    }

    pub(crate) fn from_json(v: &Value) -> Option<Rights> {
        v.is_object().then(|| Rights {
            see: strings(&v["see"]),
            edit: strings(&v["edit"]),
        })
    }
}

/// The ids of JSON array `v` (others left out).
pub(super) fn ids_of(v: &Value) -> Vec<String> {
    strings(v).into_iter().filter(|i| is_id(i)).collect()
}

/// Field `k` of `v` as an id (`None` when it is missing or not one).
pub(super) fn id_field(v: &Value, k: &str) -> Option<String> {
    v[k].as_str().filter(|i| is_id(i)).map(str::to_owned)
}

impl SetEntry {
    /// As the library keeps it: `{"id", "kind", "name", "item"?, "data"?, "rev",
    /// "changed"?}`.
    pub fn to_json(&self) -> Value {
        let mut v = json!({"id": self.id, "kind": self.kind, "name": self.name, "rev": self.rev});
        if let Some(i) = &self.item {
            v["item"] = json!(i);
        }
        if let Some(d) = &self.data {
            v["data"] = d.clone();
        }
        if self.changed != 0 {
            v["changed"] = json!(self.changed);
        }
        v
    }

    /// As kept or answered (`None`: no id). An `item` that isn't an id is left out, and so
    /// are fields it doesn't know (ones older versions wrote).
    pub fn from_json(v: &Value) -> Option<SetEntry> {
        Some(SetEntry {
            id: id_field(v, "id")?,
            kind: v["kind"].as_str().unwrap_or("").to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            item: id_field(v, "item"),
            data: v.get("data").filter(|d| !d.is_null()).cloned(),
            rev: v["rev"].as_u64().unwrap_or(0),
            changed: v["changed"].as_u64().unwrap_or(0),
        })
    }
}

impl SetFolder {
    /// As the library answers and keeps it: `{"id", "name", "parent"?, "data"?,
    /// "changed"?}`.
    pub fn to_json(&self) -> Value {
        let mut v = json!({"id": self.id, "name": self.name});
        if let Some(p) = &self.parent {
            v["parent"] = json!(p);
        }
        if let Some(d) = &self.data {
            v["data"] = d.clone();
        }
        if self.changed != 0 {
            v["changed"] = json!(self.changed);
        }
        v
    }

    /// As kept (`None`: no id).
    pub fn from_json(v: &Value) -> Option<SetFolder> {
        Some(SetFolder {
            id: id_field(v, "id")?,
            name: v["name"].as_str().unwrap_or("").to_owned(),
            parent: id_field(v, "parent"),
            data: v.get("data").filter(|d| !d.is_null()).cloned(),
            changed: v["changed"].as_u64().unwrap_or(0),
        })
    }
}

/// The times of JSON object `v` by key (`""` or an id), others left out.
pub(super) fn times_of(v: &Value) -> BTreeMap<String, u64> {
    v.as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.is_empty() || is_id(k))
        .filter_map(|(k, t)| Some((k.clone(), t.as_u64()?)))
        .collect()
}

/// What [`Set::stamp_since`] found and stamped: things put in another list than they
/// were in, and lists whose order changed (both of those that were there before), and
/// whether anything was stamped at all (new ones and new lists too).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stamped {
    pub moved: Vec<String>,
    pub ordered: Vec<String>,
    pub any: bool,
}

/// The ids `media` says are media items in `layout`, from list `key` on, each folder's
/// list walked where the folder stands (each folder once).
pub(super) fn walk_layout(
    layout: &BTreeMap<String, Vec<String>>,
    key: &str,
    media: &dyn Fn(&str) -> bool,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<String>,
) {
    for id in layout.get(key).into_iter().flatten() {
        if media(id) {
            out.push(id.clone());
        } else if layout.contains_key(id) && seen.insert(id.clone()) {
            walk_layout(layout, id, media, seen, out);
        }
    }
}

impl Set {
    /// As the library answers and keeps it (the items as kept: the answers list them as
    /// they are now).
    pub fn to_json(&self) -> Value {
        let mut v = json!({"id": self.id, "name": self.name, "parent": self.parent,
            "holder": self.holder, "items": self.items, "children": self.children,
            "rights": self.rights.as_ref().map(Rights::to_json), "rev": self.rev,
            "entries": self.entries.values().map(SetEntry::to_json).collect::<Vec<_>>(),
            "folders": self.folders.values().map(SetFolder::to_json).collect::<Vec<_>>(),
            "layout": self.layout, "layout_at": self.layout_at,
            "placed": self.placed, "ordered": self.ordered});
        if let Some(b) = &self.layout_by {
            v["layout_by"] = b.clone();
        }
        v
    }

    /// As kept or answered (one kept before entries and folders: its items its whole
    /// layout).
    pub fn from_json(v: &Value) -> Option<Set> {
        let mut s = Set {
            id: v["id"].as_str().filter(|i| is_id(i))?.to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            parent: v["parent"].as_str().filter(|i| is_id(i)).map(str::to_owned),
            holder: v["holder"].as_str().map(str::to_owned),
            items: ids_of(&v["items"]),
            children: ids_of(&v["children"]),
            rights: Rights::from_json(&v["rights"]),
            rev: v["rev"].as_u64().unwrap_or(0),
            entries: v["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(SetEntry::from_json)
                .map(|e| (e.id.clone(), e))
                .collect(),
            folders: v["folders"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(SetFolder::from_json)
                .map(|f| (f.id.clone(), f))
                .collect(),
            layout: v["layout"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| k.is_empty() || is_id(k))
                .map(|(k, l)| (k.clone(), ids_of(l)))
                .collect(),
            layout_at: v["layout_at"].as_u64().unwrap_or(0),
            layout_by: v.get("layout_by").filter(|b| b.is_object()).cloned(),
            placed: times_of(&v["placed"]),
            ordered: times_of(&v["ordered"]),
        };
        s.settle();
        Some(s)
    }

    /// Puts right what always holds, after any change to the set (made here, or read from
    /// a file):
    /// - every entry, folder and media item of the set is in exactly one layout list (the
    ///   first place it is met, walking from the top); ids the set doesn't have are
    ///   dropped; the list of a folder no longer there is added to the end of the top;
    ///   a folder in no list (or only in a loop of folders) goes to the end of the top
    ///   with its own list; an entry or media item in no list too;
    /// - a folder's `parent` is the folder whose list holds it (the layout is the truth);
    /// - the media items inside each list are in the order `items` has them (a change to
    ///   `items` reorders them in place; a change to the layout calls
    ///   [`items_follow_layout`](Self::items_follow_layout) first, so its order holds);
    /// - `items` is the media items in layout order, each folder walked where it stands;
    /// - every thing in the layout has a time in `placed`, every list one in `ordered` and
    ///   every folder its `changed` (one not known, as in a set kept before these were:
    ///   `layout_at`); `layout_at` is the newest of them.
    ///
    /// A set with no entries and no folders: its layout is `{"": items}`.
    pub(crate) fn settle(&mut self) {
        let mut once = BTreeSet::new();
        self.items.retain(|i| once.insert(i.clone()));
        let place: HashMap<String, usize> = self
            .items
            .iter()
            .enumerate()
            .map(|(n, i)| (i.clone(), n))
            .collect();
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        {
            let (entries, folders) = (&self.entries, &self.folders);
            let known = |id: &str| {
                entries.contains_key(id) || folders.contains_key(id) || place.contains_key(id)
            };
            let mut lists = std::mem::take(&mut self.layout);
            let mut placed: BTreeSet<String> = BTreeSet::new();
            let mut todo = vec![String::new()];
            loop {
                // (Depth-first from what is placed: each folder's list walked once, after
                // the folder found its place, so the folders form a tree.)
                while let Some(key) = todo.pop() {
                    let kept: Vec<String> = lists
                        .remove(&key)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|id| known(id) && placed.insert(id.clone()))
                        .collect();
                    todo.extend(kept.iter().filter(|i| folders.contains_key(*i)).cloned());
                    out.entry(key).or_default().extend(kept);
                }
                // What the lists of folders no longer there hold: to the top.
                let mut more = Vec::new();
                let orphans: Vec<String> = lists
                    .keys()
                    .filter(|k| !folders.contains_key(*k))
                    .cloned()
                    .collect();
                for k in orphans {
                    for id in lists.remove(&k).unwrap_or_default() {
                        if known(&id) && placed.insert(id.clone()) {
                            more.push(id);
                        }
                    }
                }
                // A folder in no list walked: one at a time, one no other such folder
                // holds first, so what it holds stays in it.
                if more.is_empty() {
                    let held: BTreeSet<&String> = lists.values().flatten().collect();
                    let loose: Vec<String> = folders
                        .keys()
                        .filter(|f| !placed.contains(*f))
                        .cloned()
                        .collect();
                    let pick = loose
                        .iter()
                        .find(|f| !held.contains(f))
                        .or(loose.first())
                        .cloned();
                    if let Some(f) = pick {
                        placed.insert(f.clone());
                        more.push(f);
                    }
                }
                if more.is_empty() {
                    break;
                }
                todo.extend(more.iter().filter(|i| folders.contains_key(*i)).cloned());
                out.entry(String::new()).or_default().extend(more);
            }
            // Entries and media items in no list: at the end of the top.
            let mut tail: Vec<String> = Vec::new();
            for id in entries.keys().chain(self.items.iter()) {
                if placed.insert(id.clone()) {
                    tail.push(id.clone());
                }
            }
            out.entry(String::new()).or_default().extend(tail);
        }
        for (k, list) in &out {
            for id in list {
                if let Some(f) = self.folders.get_mut(id) {
                    f.parent = (!k.is_empty()).then(|| k.clone());
                }
            }
        }
        // The media items in each list in the order `items` has them, in their places.
        for list in out.values_mut() {
            let slots: Vec<usize> = (0..list.len())
                .filter(|n| place.contains_key(&list[*n]))
                .collect();
            let mut media: Vec<String> = slots.iter().map(|n| list[*n].clone()).collect();
            media.sort_by_key(|i| place[i]);
            for (n, m) in slots.into_iter().zip(media) {
                list[n] = m;
            }
        }
        let mut items = Vec::with_capacity(self.items.len());
        walk_layout(
            &out,
            "",
            &|i| place.contains_key(i),
            &mut BTreeSet::new(),
            &mut items,
        );
        // A time for each thing, each list and each folder (one not known: the layout's),
        // none for what is gone; the layout's the newest of them.
        let at = self.layout_at;
        let mut was = std::mem::take(&mut self.placed);
        self.placed = out
            .values()
            .flatten()
            .map(|id| (id.clone(), was.remove(id).unwrap_or(at)))
            .collect();
        let mut was = std::mem::take(&mut self.ordered);
        self.ordered = out
            .keys()
            .map(|k| (k.clone(), was.remove(k).unwrap_or(at)))
            .collect();
        for f in self.folders.values_mut().filter(|f| f.changed == 0) {
            f.changed = at;
        }
        self.layout_at = self
            .placed
            .values()
            .chain(self.ordered.values())
            .chain(self.folders.values().map(|f| &f.changed))
            .fold(at, |a, t| a.max(*t));
        self.layout = out;
        self.items = items;
    }

    /// `items` put in the layout's order (each folder walked where it stands), any in no
    /// list kept after them: what a change to the layout calls before
    /// [`settle`](Self::settle), so that its order holds over the items' old one.
    pub(crate) fn items_follow_layout(&mut self) {
        let mine: BTreeSet<&str> = self.items.iter().map(String::as_str).collect();
        let mut now = Vec::with_capacity(self.items.len());
        walk_layout(
            &self.layout,
            "",
            &|i| mine.contains(i),
            &mut BTreeSet::new(),
            &mut now,
        );
        let walked: BTreeSet<&str> = now.iter().map(String::as_str).collect();
        let rest: Vec<String> = self
            .items
            .iter()
            .filter(|i| !walked.contains(i.as_str()))
            .cloned()
            .collect();
        now.extend(rest);
        self.items = now;
    }

    /// The list (folder id, "" the top) that holds `id`.
    pub(crate) fn list_of(&self, id: &str) -> Option<&str> {
        self.layout
            .iter()
            .find(|(_, l)| l.iter().any(|x| x == id))
            .map(|(k, _)| k.as_str())
    }

    /// When entry, folder or media item `id` was last put in the list it is in (Unix ms;
    /// one not known: `layout_at`).
    pub fn placed_at(&self, id: &str) -> u64 {
        self.placed.get(id).copied().unwrap_or(self.layout_at)
    }

    /// When list `list`'s order was last given (a folder's id, "" the top; Unix ms; one
    /// not known: `layout_at`).
    pub fn ordered_at(&self, list: &str) -> u64 {
        self.ordered.get(list).copied().unwrap_or(self.layout_at)
    }

    /// When folder `id`'s name or data last changed (Unix ms; one not known:
    /// `layout_at`).
    pub fn folder_changed_at(&self, id: &str) -> u64 {
        self.folders
            .get(id)
            .map(|f| f.changed)
            .filter(|t| *t != 0)
            .unwrap_or(self.layout_at)
    }

    /// `id` put where it is at `at` (`layout_at` raised to it when newer).
    pub fn set_placed(&mut self, id: &str, at: u64) {
        self.placed.insert(id.to_owned(), at);
        self.layout_at = self.layout_at.max(at);
    }

    /// List `list`'s order given at `at` (`layout_at` raised to it when newer).
    pub fn set_ordered(&mut self, list: &str, at: u64) {
        self.ordered.insert(list.to_owned(), at);
        self.layout_at = self.layout_at.max(at);
    }

    /// Folder `id`'s name or data changed at `at` (`layout_at` raised to it when newer).
    pub fn set_folder_changed(&mut self, id: &str, at: u64) {
        if let Some(f) = self.folders.get_mut(id) {
            f.changed = at;
            self.layout_at = self.layout_at.max(at);
        }
    }

    /// The time for a change made now: Unix ms, later than every time the set holds.
    pub fn time_now(&self) -> u64 {
        idn_common::epoch::millis().max(self.layout_at + 1)
    }

    /// Stamps with time `at` what changed since the layout was `was`: each thing in
    /// another list than it was (or new) as placed, each list whose order changed (or new)
    /// as ordered. What it found ([`Stamped`]).
    pub fn stamp_since(&mut self, was: &BTreeMap<String, Vec<String>>, at: u64) -> Stamped {
        let list_was: HashMap<&str, &str> = was
            .iter()
            .flat_map(|(k, l)| l.iter().map(move |i| (i.as_str(), k.as_str())))
            .collect();
        let (mut put, mut st) = (Vec::new(), Stamped::default());
        let mut lists = Vec::new();
        for (k, l) in &self.layout {
            for id in l {
                match list_was.get(id.as_str()) {
                    Some(w) if *w == k.as_str() => {}
                    Some(_) => {
                        st.moved.push(id.clone());
                        put.push(id.clone());
                    }
                    None => put.push(id.clone()),
                }
            }
            match was.get(k) {
                None => lists.push(k.clone()),
                Some(w) => {
                    // (The order of those in the list both before and now.)
                    let now: HashSet<&str> = l.iter().map(String::as_str).collect();
                    let before: HashSet<&str> = w.iter().map(String::as_str).collect();
                    let a = w.iter().filter(|i| now.contains(i.as_str()));
                    let b = l.iter().filter(|i| before.contains(i.as_str()));
                    if a.ne(b) {
                        st.ordered.push(k.clone());
                        lists.push(k.clone());
                    }
                }
            }
        }
        st.any = !put.is_empty() || !lists.is_empty();
        for id in &put {
            self.set_placed(id, at);
        }
        for k in &lists {
            self.set_ordered(k, at);
        }
        st
    }

    /// How deep folder `id` is (a folder at the top: 1; the top itself, "": 0).
    pub(crate) fn folder_depth(&self, id: &str) -> usize {
        let (mut n, mut at) = (0, Some(id));
        while let Some(f) = at
            .filter(|f| !f.is_empty())
            .and_then(|f| self.folders.get(f))
        {
            n += 1;
            if n > self.folders.len() {
                break;
            }
            at = f.parent.as_deref();
        }
        n
    }

    /// Folder `id` and every folder in it (at any depth), with each one's level (`id`: 1).
    pub(crate) fn folder_branch(&self, id: &str) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut todo = vec![(id.to_owned(), 1)];
        while let Some((f, level)) = todo.pop() {
            if !seen.insert(f.clone()) {
                continue;
            }
            for x in self.layout.get(&f).into_iter().flatten().rev() {
                if self.folders.contains_key(x) {
                    todo.push((x.clone(), level + 1));
                }
            }
            out.push((f, level));
        }
        out
    }
}

impl Root {
    pub(crate) fn to_json(&self) -> Value {
        let mut v = json!({"path": self.path.to_string_lossy(), "write": self.write,
            "all_files": self.all_files, "shared_index": self.shared_index});
        if let Some(m) = &self.mount {
            v["mount"] = json!(m.to_string_lossy());
        }
        v
    }

    /// As kept: an object, or (before the switches) the path alone.
    pub(crate) fn from_json(v: &Value) -> Option<Root> {
        if let Some(p) = v.as_str() {
            return Some(Root {
                path: PathBuf::from(p),
                ..Default::default()
            });
        }
        Some(Root {
            path: PathBuf::from(v["path"].as_str()?),
            write: v["write"] == true,
            all_files: v["all_files"] == true,
            shared_index: v["shared_index"] == true,
            mount: v["mount"].as_str().map(PathBuf::from),
        })
    }
}
