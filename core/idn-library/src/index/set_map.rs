//! The index's sets, by id, and which of them changed since the index was last written
//! ([`Sets`]), so a write looks only at those, and inside a large set only at what a
//! change says it touched ([`Touch`]; [`super::journal`]).
//!
//! A change through [`Sets::get_mut`], [`Sets::insert`] or [`Sets::remove`] marks the
//! whole set changed: the next write compares all of it with what was written (and still
//! writes only the parts that differ). A change through [`Sets::edit`] says what it
//! touched: entries, folders and layout lists by id. The rest of a set touched at all (its
//! name, items, revision, layout time and such) is always compared. So a change that says
//! nothing is never missed, only looked at whole.

use super::Set;
use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

/// What of one set changed since the index was last written, beside its head (always
/// compared): every part when `whole`, else the entries, folders and layout lists named.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Touch {
    pub(super) whole: bool,
    pub(super) entries: BTreeSet<String>,
    pub(super) folders: BTreeSet<String>,
    /// Layout lists by folder id ("" the set's top): their ids, their order's time and the
    /// times their ids were put there.
    pub(super) lists: BTreeSet<String>,
}

impl Touch {
    /// Entry `id` changed, came or went.
    pub(crate) fn entry(&mut self, id: &str) {
        if !self.whole {
            self.entries.insert(id.to_owned());
        }
    }

    /// Each entry of `ids` changed, came or went.
    pub(crate) fn entries<'a>(&mut self, ids: impl IntoIterator<Item = &'a String>) {
        for id in ids {
            self.entry(id);
        }
    }

    /// Folder `id` changed (its name, data, parent or time), came or went.
    pub(crate) fn folder(&mut self, id: &str) {
        if !self.whole {
            self.folders.insert(id.to_owned());
        }
    }

    /// Layout list `key` ("" the top) changed: what it holds or their order, when it was
    /// ordered, or when one of its ids was put there; or it came or went.
    pub(crate) fn list(&mut self, key: &str) {
        if !self.whole {
            self.lists.insert(key.to_owned());
        }
    }

    /// Anything of the set may have changed: compared whole.
    pub(crate) fn all(&mut self) {
        *self = Touch {
            whole: true,
            ..Default::default()
        };
    }
}

/// The sets, by id (read as a map), with what changed in them since the last write.
#[derive(Debug, Default, Clone)]
pub(crate) struct Sets {
    map: BTreeMap<String, Set>,
    /// Set id → what changed in it since the last write (a set no longer in `map`: gone).
    touched: RefCell<BTreeMap<String, Touch>>,
    /// The sets known to be settled ([`Set::settle`]): read from the files, or kept so by
    /// every change since through [`Sets::edit`]. Any other change forgets it.
    settled: BTreeSet<String>,
}

impl PartialEq for Sets {
    fn eq(&self, other: &Sets) -> bool {
        self.map == other.map
    }
}

impl std::ops::Deref for Sets {
    type Target = BTreeMap<String, Set>;
    fn deref(&self) -> &BTreeMap<String, Set> {
        &self.map
    }
}

impl Sets {
    /// Set `id` to change in any way: marked changed whole.
    pub(crate) fn get_mut<Q>(&mut self, id: &Q) -> Option<&mut Set>
    where
        String: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let (k, _) = self.map.get_key_value(id)?;
        let k = k.clone();
        self.touched.get_mut().entry(k.clone()).or_default().all();
        self.settled.remove::<str>(k.as_str());
        self.map.get_mut(id)
    }

    /// Set `s` kept as `id` (a new one, or in place of the one there): marked changed
    /// whole.
    pub(crate) fn insert(&mut self, id: String, s: Set) -> Option<Set> {
        self.touched.get_mut().entry(id.clone()).or_default().all();
        self.settled.remove(&id);
        self.map.insert(id, s)
    }

    /// Set `id` taken away (marked, so the next write says it went).
    pub(crate) fn remove<Q>(&mut self, id: &Q) -> Option<Set>
    where
        String: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let (k, s) = self.map.remove_entry(id)?;
        self.touched.get_mut().entry(k.clone()).or_default().all();
        self.settled.remove::<str>(k.as_str());
        Some(s)
    }

    /// Set `id` to change, with what to note the parts it changes in: its head (anything
    /// but entries, folders and layout lists) is compared whatever is noted. A change made
    /// so keeps the set settled (it settles it again, or changes nothing settling looks
    /// at).
    pub(crate) fn edit(&mut self, id: &str) -> Option<(&mut Set, &mut Touch)> {
        let s = self.map.get_mut(id)?;
        let t = self.touched.get_mut().entry(id.to_owned()).or_default();
        Some((s, t))
    }

    /// Set `id` settled now unless it is known to be (then marked changed whole): a change
    /// that relies on it being settled and doesn't settle it again calls this first.
    pub(crate) fn settle_unknown(&mut self, id: &str) {
        if self.settled.contains(id) {
            return;
        }
        if let Some(s) = self.map.get_mut(id) {
            s.settle();
            self.touched
                .get_mut()
                .entry(id.to_owned())
                .or_default()
                .all();
            self.settled.insert(id.to_owned());
        }
    }

    /// Set `id` known to be settled (just settled by its change).
    pub(crate) fn mark_settled(&mut self, id: &str) {
        if self.map.contains_key(id) {
            self.settled.insert(id.to_owned());
        }
    }

    /// What changed since the last write, taken (the next write starts afresh).
    pub(super) fn take_touched(&self) -> BTreeMap<String, Touch> {
        self.touched.take()
    }

    /// Just read from the files: nothing changed since, every set settled.
    pub(super) fn loaded(&mut self) {
        self.touched.get_mut().clear();
        self.settled = self.map.keys().cloned().collect();
    }
}
