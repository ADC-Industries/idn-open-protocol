//! Items a restore is bringing back, listed before their files are here: from the copy's
//! index the library knows at once what will be in it ([`LibraryServer::expect_back`]),
//! and lists each such item with what is still owed of it ([`crate::Coming`]) until its
//! files are in. Which come first can be said while the restore runs
//! ([`LibraryServer::coming_first`]).
//!
//! Kept in memory, for as long as the restore runs: an item whose files didn't come
//! (stopped, or one that failed) is no longer listed after it, and is listed again when the
//! restore is run again.

use super::*;
use std::collections::{BTreeSet, HashMap};

/// The library looks at its folder again at most this often for files a restore put in
/// place: a look walks the whole folder.
const LOOK_EVERY: Duration = Duration::from_secs(2);

/// Why an item listed as coming can't be played or fetched yet (the refusal begins so).
pub const COMING: &str = "coming: the item's files are still being restored";

/// How far a restore's items are ([`LibraryServer::coming_counts`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ComingCounts {
    /// Items the restore brings back.
    pub items: u64,
    /// Those whose files are all in.
    pub here: u64,
    /// Bytes of the others' files not in yet.
    pub owed_bytes: u64,
}

impl ComingCounts {
    /// `{"of", "here", "coming", "owed_bytes"}`.
    pub fn to_json(&self) -> Value {
        json!({"of": self.items, "here": self.here,
            "coming": self.items.saturating_sub(self.here), "owed_bytes": self.owed_bytes})
    }
}

/// The restore's items, from its beginning to its end.
#[derive(Default)]
pub(super) struct ComingItems {
    /// By id, those not yet whole here.
    items: BTreeMap<String, crate::Coming>,
    /// The files owed: by their path here, their item and their bytes.
    files: HashMap<String, (String, u64)>,
    /// Items whose files are all in, for the next look to take in.
    whole: Vec<String>,
    /// Items asked for first, each with its turn.
    first: HashMap<String, usize>,
    /// How often that was said in this restore.
    said: u64,
    counts: ComingCounts,
    looked: Option<Instant>,
}

impl LibraryServer {
    /// The files a restore is about to fetch, each with its path here and its bytes
    /// (after [`expect_back`](Self::expect_back)): the items they belong to are listed
    /// from now on, each with what is owed of it, told on the feed as `added` (a recording
    /// that is here in part: `changed`).
    pub fn coming_begin(&self, files: &[(String, u64)]) {
        let mut ix = self.index.lock_ok();
        let mut now = ComingItems::default();
        {
            let expected: HashMap<&str, &str> = ix
                .gone
                .iter()
                .filter(|(.., back)| *back)
                .map(|(e, ..)| (e.path.as_str(), e.id.as_str()))
                .collect();
            for (path, bytes) in files {
                let id = match index::in_recording(path) {
                    Some((rec, _)) => expected.get(rec).map(|id| (*id).to_owned()).or_else(|| {
                        ix.by_path(rec)
                            .filter(|e| e.kind == crate::recording::KIND)
                            .map(|e| e.id.clone())
                    }),
                    None => expected.get(path.as_str()).map(|id| (*id).to_owned()),
                };
                let Some(id) = id else { continue };
                let c = now.items.entry(id.clone()).or_default();
                c.files += 1;
                c.owed_files += 1;
                c.bytes += bytes;
                c.owed_bytes += bytes;
                now.counts.owed_bytes += bytes;
                now.files.insert(path.clone(), (id, *bytes));
            }
        }
        now.counts.items = now.items.len() as u64;
        for id in now.items.keys() {
            let kind = if ix.items.contains_key(id) {
                "changed"
            } else {
                "added"
            };
            ix.note(kind, id);
        }
        let any = !now.items.is_empty();
        *self.coming.lock_ok() = now;
        if any {
            self.saved(&ix);
        }
    }

    /// The file at `path` here is in its place. Once an item's files all are, the library
    /// takes it in at its next look, at most [`LOOK_EVERY`] apart: it is an item as any
    /// other then, told as `changed`.
    pub fn coming_fetched(&self, path: &str) {
        let look = {
            let mut c = self.coming.lock_ok();
            let c = &mut *c;
            let Some((id, bytes)) = c.files.remove(path) else {
                return;
            };
            c.counts.owed_bytes = c.counts.owed_bytes.saturating_sub(bytes);
            if let Some(one) = c.items.get_mut(&id) {
                one.owed_files = one.owed_files.saturating_sub(1);
                one.owed_bytes = one.owed_bytes.saturating_sub(bytes);
                if one.owed_files == 0 {
                    c.whole.push(id);
                }
            }
            let due = !c.whole.is_empty() && c.looked.is_none_or(|t| t.elapsed() >= LOOK_EVERY);
            if due {
                c.looked = Some(Instant::now());
            }
            due
        };
        if look {
            self.rescan();
        }
    }

    /// After a look at the folder (`ix`: as it took it in): the items whose files are all
    /// here are coming no more. Whether there were any.
    pub(super) fn coming_taken(&self, ix: &mut Index) -> bool {
        let mut c = self.coming.lock_ok();
        if c.whole.is_empty() {
            return false;
        }
        let (here, not_yet): (Vec<String>, Vec<String>) = std::mem::take(&mut c.whole)
            .into_iter()
            .partition(|id| ix.items.contains_key(id));
        c.whole = not_yet;
        for id in &here {
            c.items.remove(id);
            c.counts.here += 1;
            ix.note("changed", id);
        }
        !here.is_empty()
    }

    /// The restore ended: what didn't come is listed no more (told as `removed`; a
    /// recording here in part `changed`). The counts stay until the next begins.
    pub fn coming_end(&self) {
        let mut ix = self.index.lock_ok();
        let left = {
            let mut c = self.coming.lock_ok();
            let counts = c.counts;
            let left = std::mem::take(&mut *c);
            c.counts = counts;
            left.items
        };
        if left.is_empty() {
            return;
        }
        for id in left.keys() {
            let kind = if ix.items.contains_key(id) {
                "changed"
            } else {
                "removed"
            };
            ix.note(kind, id);
        }
        self.saved(&ix);
    }

    /// Nothing counted of an earlier restore.
    pub fn coming_clear(&self) {
        self.coming_end();
        *self.coming.lock_ok() = ComingItems::default();
    }

    /// How far the restore's items are; the last one's after its end.
    pub fn coming_counts(&self) -> ComingCounts {
        self.coming.lock_ok().counts
    }

    /// [`coming_counts`](Self::coming_counts) while a restore still brings items back; `None`
    /// else.
    pub fn coming_now(&self) -> Option<ComingCounts> {
        let c = self.coming.lock_ok();
        (!c.items.is_empty()).then_some(c.counts)
    }

    /// The items `ids` to be fetched before the others, in that order, each with the items
    /// attached to it; what was asked for first before is not any more. An item whose
    /// files are here is passed over. The file on its way is finished first. How many of
    /// them are coming. Refused, naming them, for ids that are no item here nor coming, and
    /// while no restore brings items back.
    pub fn coming_first(&self, ids: &[String]) -> Result<usize, String> {
        let ix = self.index.lock_ok();
        let mut c = self.coming.lock_ok();
        if c.items.is_empty() {
            return Err("no items are being restored now".into());
        }
        let unknown: Vec<&str> = ids
            .iter()
            .map(String::as_str)
            .filter(|id| !c.items.contains_key(*id) && ix.get(id).is_none())
            .collect();
        if !unknown.is_empty() {
            return Err(format!("no such item: {}", unknown.join(", ")));
        }
        let mut first = HashMap::new();
        for (n, id) in ids.iter().enumerate() {
            if c.items.contains_key(id) {
                first.entry(id.clone()).or_insert(n);
            }
        }
        let asked = first.len();
        for (e, _, back) in &ix.gone {
            if *back
                && c.items.contains_key(&e.id)
                && let Some(n) = e.attached_to.as_ref().and_then(|to| first.get(to)).copied()
            {
                first.entry(e.id.clone()).or_insert(n);
            }
        }
        c.first = first;
        c.said += 1;
        Ok(asked)
    }

    /// How often [`coming_first`](Self::coming_first) was said in this restore.
    pub fn coming_said(&self) -> u64 {
        self.coming.lock_ok().said
    }

    /// The turn of the file coming to `path`: its item's among those asked for first, else
    /// the last.
    pub fn coming_turn(&self, path: &str) -> usize {
        let c = self.coming.lock_ok();
        c.files
            .get(path)
            .and_then(|(id, _)| c.first.get(id))
            .copied()
            .unwrap_or(usize::MAX)
    }

    /// Why item `id` has no file here: it is coming, or there is no such item.
    pub fn not_here(&self, id: &str) -> String {
        if self.coming.lock_ok().items.contains_key(id) {
            COMING.to_owned()
        } else {
            "no such item".to_owned()
        }
    }

    /// What is still owed of item `id`, while it is coming.
    pub(super) fn coming_state(&self, id: &str) -> Option<crate::Coming> {
        self.coming.lock_ok().items.get(id).copied()
    }

    /// Item `id` as listed while it is coming and not in the index yet.
    pub(super) fn coming_item(
        &self,
        ix: &Index,
        id: &str,
        meta: &BTreeMap<String, Value>,
        facts: &BTreeMap<String, (u64, u64, Value)>,
    ) -> Option<crate::Item> {
        let state = self.coming.lock_ok().items.get(id).copied()?;
        let (e, ..) = ix.gone.iter().find(|(e, _, back)| *back && e.id == id)?;
        let mut it = entry_item(ix, e, meta, facts)?;
        it.coming = Some(state);
        Some(it)
    }

    /// The items coming put into the catalog `c`, with their folders.
    pub(super) fn list_coming(
        &self,
        ix: &Index,
        c: &mut Catalog,
        meta: &BTreeMap<String, Value>,
        facts: &BTreeMap<String, (u64, u64, Value)>,
    ) {
        let coming = self.coming.lock_ok();
        if coming.items.is_empty() {
            return;
        }
        for it in &mut c.items {
            it.coming = coming.items.get(&it.id).copied();
        }
        let mut folders: BTreeSet<String> = BTreeSet::new();
        for (e, _, back) in &ix.gone {
            if !*back || ix.items.contains_key(&e.id) {
                continue;
            }
            let Some(state) = coming.items.get(&e.id) else {
                continue;
            };
            if let Some(mut it) = entry_item(ix, e, meta, facts) {
                it.coming = Some(*state);
                // (Each folder above it too.)
                let mut f = it.folder.as_str();
                while !f.is_empty() && folders.insert(f.to_owned()) {
                    f = f.rsplit_once('/').map_or("", |(up, _)| up);
                }
                c.items.push(it);
            }
        }
        c.items.sort_by(|a, b| a.id.cmp(&b.id));
        folders.extend(c.folders.drain(..));
        c.folders = folders.into_iter().collect();
    }
}
