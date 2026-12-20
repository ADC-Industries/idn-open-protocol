//! The sets' calls on a library, and the shapes they answer with.

use super::*;

/// A request's optional fields (`more`, an object; anything else: none) as its payload.
pub(super) fn payload(more: Value) -> Value {
    if more.is_object() { more } else { json!({}) }
}

pub(super) fn to_set(v: Value) -> io::Result<Set> {
    Set::from_json(&v).ok_or_else(|| io::Error::other("the library's set isn't readable"))
}

pub(super) fn to_entry(v: Value) -> io::Result<SetEntry> {
    SetEntry::from_json(&v).ok_or_else(|| io::Error::other("the library's entry isn't readable"))
}

pub(super) fn to_folder(v: Value) -> io::Result<SetFolder> {
    SetFolder::from_json(&v).ok_or_else(|| io::Error::other("the library's folder isn't readable"))
}

/// The ids of answer `v`'s field `k`.
pub(super) fn answer_ids(v: &Value, k: &str) -> Vec<String> {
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
    pub(super) fn ask_sets(&self, kind: &str, mut payload: Value) -> io::Result<Value> {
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
    pub(super) fn from_json(v: &Value) -> SetCounts {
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
