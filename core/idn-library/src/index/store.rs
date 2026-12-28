//! Opening and saving the index, aliases, the items' lookups and the feed of changes.

use super::*;

/// Items kept aside, as the files hold them: `[{"entry", "at", "back"?}]` (`"back": true`:
/// expected back from a copy of the library).
pub(super) fn gone_json<'a>(gone: impl IntoIterator<Item = &'a (Entry, u64, bool)>) -> Value {
    json!(
        gone.into_iter()
            .map(|(e, at, back)| {
                let mut g = json!({"entry": e.to_json(), "at": at});
                if *back {
                    g["back"] = json!(true);
                }
                g
            })
            .collect::<Vec<_>>()
    )
}

/// The items kept aside in [`gone_json`]'s `v`.
pub(super) fn gone_from(v: &Value) -> VecDeque<(Entry, u64, bool)> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| {
            Some((
                Entry::from_json(&g["entry"])?,
                g["at"].as_u64().unwrap_or(0),
                g["back"] == true,
            ))
        })
        .collect()
}

impl Index {
    /// The index of the library at `dir` (empty when there is none yet). One that can't
    /// be read is set aside (said in the log) and the index starts empty: [`Index::load`]
    /// refuses instead.
    pub fn open(dir: &Path) -> Index {
        Index::load(dir).unwrap_or_else(|e| {
            let mut path = dir.join(META_DIR).join(INDEX_FILE);
            if !path.is_file() {
                path = dir.join(META_DIR).join(OLD_INDEX_FILE);
            }
            let why = idn_common::fsutil::load_saved(&path, |_| None::<()>)
                .err()
                .unwrap_or_else(|| e.to_string());
            idn_open_protocol::log::log(&format!("library: {why}"));
            Index {
                dir: dir.to_owned(),
                ..Default::default()
            }
        })
    }

    /// The index of the library at `dir` (empty when there is none yet); an error when
    /// its file is there but can't be read (read as empty, every item got a new
    /// id, and marks, the trash and the indexed folders were lost at the next save).
    pub fn load(dir: &Path) -> io::Result<Index> {
        let mut ix = Index {
            dir: dir.to_owned(),
            ..Default::default()
        };
        let seen = journal::FilesSeen::now(dir)?;
        // (Its file, else one kept as JSON before: brought over at the next write.)
        let read = |path: &Path| match std::fs::read(path) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        };
        let unreadable = |path: &Path, why: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} can't be read ({why}): put it right, or move it away to start the \
                     index afresh",
                    path.display()
                ),
            )
        };
        let (v, old) = match read(&ix.file())? {
            Some(b) => {
                let v = journal::read_snapshot(&b)
                    .ok_or_else(|| unreadable(&ix.file(), "damaged or cut short".into()))?;
                (v, false)
            }
            None => match read(&ix.old_file())? {
                Some(b) => {
                    let v = serde_json::from_slice::<Value>(&b)
                        .map_err(|e| unreadable(&ix.old_file(), e.to_string()))?;
                    (v, true)
                }
                None => {
                    journal::replay(&mut ix, false, seen)?;
                    ix.set_events_start();
                    ix.follow_all();
                    return Ok(ix);
                }
            },
        };
        ix.take_meta(&v);
        for e in v["items"].as_array().into_iter().flatten() {
            ix.take_item(e);
        }
        for t in v["trash"].as_array().into_iter().flatten() {
            if let Some(t) = Trashed::from_json(t) {
                ix.trash.insert(t.entry.id.clone(), t);
            }
        }
        ix.take_gone(&v["gone"]);
        if let Some(m) = v["marks"].as_object() {
            for (holder, ids) in m {
                ix.marks
                    .insert(holder.clone(), strings(ids).into_iter().collect());
            }
        }
        for s in v["sets"].as_array().into_iter().flatten() {
            if let Some(s) = Set::from_json(s) {
                ix.sets.insert(s.id.clone(), s);
            }
        }
        if let Some(a) = v["aliases"].as_object() {
            for (from, to) in a {
                if let Some(to) = to.as_str().filter(|t| is_id(t) && is_id(from)) {
                    ix.put_alias(from, to);
                }
            }
        }
        for u in v["unneeded"].as_array().into_iter().flatten() {
            if let Some(u) = Unneeded::from_json(u) {
                ix.unneeded.insert(u.name(), u);
            }
        }
        for r in v["replaced"].as_array().into_iter().flatten() {
            if let Some(r) = Replaced::from_json(r) {
                ix.replaced.insert(r.id.clone(), r);
            }
        }
        // The changes since the snapshot, from the journal.
        journal::replay(&mut ix, old, seen)?;
        ix.set_events_start();
        ix.follow_all();
        Ok(ix)
    }

    /// The sets' events kept from the place now on (those before it are not known here).
    pub(super) fn set_events_start(&mut self) {
        self.set_events.clear();
        self.set_events_from = self.seq;
    }

    /// The settings and counters kept beside the items ("meta" in the file and journal).
    pub(super) fn meta_json(&self) -> Value {
        let mut v = json!({
            "seq": self.seq,
            "trash_days": self.trash_days,
            "roots": self.roots.iter().map(|(n, r)| (n.clone(), r.to_json())).collect::<serde_json::Map<_, _>>(),
            "top_sets": self.top_sets,
        });
        if self.previews != crate::proxy::Previews::default() {
            v["previews"] = self.previews.to_json();
        }
        if self.switcher_recordings_out {
            v["backup_switcher_recordings"] = json!(false);
        }
        if self.uploads_held {
            v["uploads_held"] = json!(true);
        }
        if self.trash_age != TrashAge::default() {
            v["trash_age"] = self.trash_age.to_json();
        }
        if !self.servers.is_empty() {
            let servers = self.servers.iter();
            v["servers"] = servers
                .map(|(id, days)| (id.clone(), json!({ "trash_days": days })))
                .collect::<serde_json::Map<_, _>>()
                .into();
        }
        v
    }

    pub(super) fn take_meta(&mut self, v: &Value) {
        self.seq = v["seq"].as_u64().unwrap_or(0);
        self.trash_days = v["trash_days"].as_u64().unwrap_or(0);
        // (Ones out of bounds, written by hand: the defaults.)
        self.previews = crate::proxy::Previews::default()
            .with(&v["previews"])
            .unwrap_or_default();
        self.switcher_recordings_out = v["backup_switcher_recordings"] == false;
        self.uploads_held = v["uploads_held"] == true;
        self.trash_age = TrashAge::from_json(&v["trash_age"]);
        self.servers = v["servers"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, s)| Some((id.clone(), s["trash_days"].as_u64()?.clamp(1, 365))))
            .collect();
        self.roots = v["roots"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(n, r)| Some((n.clone(), Root::from_json(r)?)))
            .collect();
        self.top_sets = strings(&v["top_sets"]);
    }

    pub(super) fn take_gone(&mut self, v: &Value) {
        self.gone = gone_from(v);
    }

    /// The whole index as its snapshot file holds it.
    pub(super) fn snapshot(&self) -> Value {
        self.snapshot_with(&self.sets)
    }

    /// [`snapshot`](Self::snapshot), with `sets` as its sets (the library's own part of an
    /// index with shares: [`Index::part`]).
    pub(super) fn snapshot_with(&self, sets: &Sets) -> Value {
        let mut v = self.meta_json();
        v["items"] = json!(self.items.values().map(Entry::to_json).collect::<Vec<_>>());
        v["trash"] = json!(
            self.trash
                .values()
                .map(Trashed::to_json)
                .collect::<Vec<_>>()
        );
        v["marks"] = json!(self.marks);
        v["gone"] = gone_json(&self.gone);
        v["sets"] = json!(sets.values().map(Set::to_json).collect::<Vec<_>>());
        v["aliases"] = json!(self.aliases);
        v["replaced"] = json!(
            self.replaced
                .values()
                .map(Replaced::to_json)
                .collect::<Vec<_>>()
        );
        if !self.unneeded.is_empty() {
            v["unneeded"] = json!(
                self.unneeded
                    .values()
                    .map(Unneeded::to_json)
                    .collect::<Vec<_>>()
            );
        }
        v
    }

    pub(super) fn file(&self) -> PathBuf {
        self.dir.join(META_DIR).join(INDEX_FILE)
    }

    pub(super) fn old_file(&self) -> PathBuf {
        self.dir.join(META_DIR).join(OLD_INDEX_FILE)
    }

    /// Writes what changed since the last write: a line in the journal for each item, set,
    /// alias or setting changed; the whole index once the journal is long (or at the
    /// first write), the journal then emptied.
    /// Refused, nothing written, when the library's folder has another index now than the one
    /// read, or none any more (a disk mounted there since, or taken away).
    /// A share whose index is on it gets its part (when no other server wrote there since
    /// this one read it; else after [`Index::follow_shares`]).
    pub fn save(&self) -> io::Result<()> {
        self.save_parts(false)
    }

    /// Writes the whole index, the journal folded into it.
    pub fn save_whole(&self) -> io::Result<()> {
        self.save_parts(true)
    }

    /// [`save`](Self::save), what changed written as one journal record where each part of
    /// it is a different kind of thing (an item, a version, a set): a stop mid-write leaves
    /// all of it or none. (Write what was there before first, so only the change is in it.)
    pub fn save_as_one(&self) -> io::Result<()> {
        self.written.borrow_mut().together = true;
        let r = self.save_parts(false);
        self.written.borrow_mut().together = false;
        r
    }

    pub(super) fn save_parts(&self, whole: bool) -> io::Result<()> {
        let shares = self.shared_roots();
        if shares.is_empty() {
            return journal::save(self, &self.sets, whole);
        }
        // The library's own part (its sets this index's own, not copied, and what the shares
        // don't have yet), then each share's (one out of reach or busy now: kept for the next
        // write).
        let own = self.part(None);
        own.written.swap(&self.written);
        let wrote = journal::save(&own, &self.sets, whole);
        own.written.swap(&self.written);
        wrote?;
        // (A server writes them with its index let go.)
        if self.shares_apart {
            return Ok(());
        }
        for n in shares {
            if let Err(e) = self.write_share(&n, whole, shared::Wait::Yes) {
                idn_open_protocol::log::log(&format!("library: share {n}: not written: {e}"));
            }
        }
        Ok(())
    }

    /// How many lines the journal holds (not yet folded into the snapshot).
    pub(crate) fn journal_lines(&self) -> usize {
        journal::lines(self)
    }

    /// What id `id` answers as: the item an alias was merged into, else itself.
    pub fn resolve<'a>(&'a self, id: &'a str) -> &'a str {
        self.aliases.get(id).map_or(id, String::as_str)
    }

    /// Makes `from` an alias of item `to` (kept for ever; aliases of `from` follow it to
    /// `to`).
    pub(crate) fn put_alias(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        self.remove_alias(from);
        let followers: Vec<String> = self
            .alias_of
            .remove(from)
            .map(|s| s.into_iter().collect())
            .unwrap_or_default();
        for f in followers {
            self.aliases.insert(f.clone(), to.to_owned());
            self.alias_of.entry(to.to_owned()).or_default().insert(f);
        }
        self.aliases.insert(from.to_owned(), to.to_owned());
        self.alias_of
            .entry(to.to_owned())
            .or_default()
            .insert(from.to_owned());
    }

    /// `from` no longer an alias.
    pub(crate) fn remove_alias(&mut self, from: &str) {
        if let Some(to) = self.aliases.remove(from) {
            unlink(&mut self.alias_of, &to, from);
        }
    }

    /// Item `id`'s aliases (ids merged into it).
    pub fn aliases_of(&self, id: &str) -> Vec<String> {
        self.alias_of
            .get(id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The items attached to item `id`, with their roles.
    pub fn attachments_of(&self, id: &str) -> Vec<(String, String)> {
        self.attached
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|a| Some((a.clone(), self.items.get(a)?.role.clone())))
            .collect()
    }

    /// The sets, by id.
    pub fn sets(&self) -> &BTreeMap<String, Set> {
        &self.sets
    }

    /// Item record `v` as read from the files taken in: put among the items, or, one whose
    /// file isn't held here ([`not_held`]), left out (one with its id taken out) and noted
    /// in [`Index::not_held`]. Whether it was an item.
    pub(super) fn take_item(&mut self, v: &Value) -> bool {
        let Some(e) = Entry::from_json(v) else {
            return false;
        };
        if not_held(v) {
            self.take(&e.id);
            self.not_held.insert(e.id);
        } else {
            self.not_held.remove(&e.id);
            self.put(e);
        }
        true
    }

    /// How many items the files record as not held here (written by older versions),
    /// left out as they were read: gone from the files at the next write.
    pub fn not_held_count(&self) -> usize {
        self.not_held.len()
    }

    /// Puts `e` among the items (in place of one with its id) and in the lookups. In place
    /// of itself at another path, its SHA-256 is no longer known to be of the file at its
    /// path ([`Entry::sha_here`]); what moves the file with it takes it out first.
    pub(crate) fn put(&mut self, mut e: Entry) {
        if self.take(&e.id).is_some_and(|was| was.path != e.path) {
            e.sha_here = false;
        }
        // (A copy of other bytes in the bucket is the item's no more, but kept as a version.)
        let stale = Self::without_stale_copy(&mut e);
        let id = e.id.clone();
        if let Some(to) = &e.attached_to {
            self.attached
                .entry(to.clone())
                .or_default()
                .insert(e.id.clone());
        }
        self.paths
            .entry(e.path.clone())
            .or_default()
            .insert(e.id.clone());
        if let Some(sha) = &e.sha256 {
            self.shas
                .entry(sha.clone())
                .or_default()
                .insert(e.id.clone());
        }
        self.items.insert(e.id.clone(), e);
        if let Some(a) = stale {
            self.keep_old_copy(&a, &id);
        }
        self.recount(&id);
    }

    /// Takes item `id` out of the items and the lookups.
    pub(crate) fn take(&mut self, id: &str) -> Option<Entry> {
        let e = self.items.remove(id)?;
        if let Some(to) = &e.attached_to {
            unlink(&mut self.attached, to, id);
        }
        unlink(&mut self.paths, &e.path, id);
        if let Some(sha) = &e.sha256 {
            unlink(&mut self.shas, sha, id);
        }
        self.recount(id);
        Some(e)
    }

    pub(crate) fn note(&mut self, kind: &'static str, id: &str) {
        self.note_with(kind, id, None);
    }

    /// A change told on the feed with more about it ([`Change::detail`]). An item's
    /// `added`, `changed` and `data_changed` raise its [`Entry::rev`].
    pub(crate) fn note_with(&mut self, kind: &'static str, id: &str, detail: Option<Value>) {
        if matches!(kind, "added" | "changed" | "data_changed")
            && let Some(e) = self.items.get_mut(id)
        {
            e.rev += 1;
            self.owe(id);
        }
        self.tell(kind, id, detail);
    }

    /// A change told on the feed as it is (its revision as it came: another server's,
    /// [`shared`]).
    pub(crate) fn tell(&mut self, kind: &'static str, id: &str, detail: Option<Value>) {
        let rights = (kind == "set_changed")
            .then(|| self.set_rights(id).cloned())
            .flatten();
        self.tell_to(kind, id, detail, rights);
    }

    /// [`tell`](Self::tell), a set's change with who may see that set: for one that is
    /// gone from the index by now.
    pub(crate) fn tell_to(
        &mut self,
        kind: &'static str,
        id: &str,
        detail: Option<Value>,
        rights: Option<Rights>,
    ) {
        self.seq += 1;
        if kind != "set_changed" {
            self.recount(id);
        } else {
            // (Kept apart too, for catching up.)
            self.set_events.push_back(Change {
                seq: self.seq,
                kind,
                id: id.to_owned(),
                detail: detail.clone(),
                rights: rights.clone(),
            });
            while self.set_events.len() > SET_EVENTS_KEPT {
                if let Some(c) = self.set_events.pop_front() {
                    self.set_events_from = c.seq;
                }
            }
        }
        self.changes.push_back(Change {
            seq: self.seq,
            kind,
            id: id.to_owned(),
            detail,
            rights,
        });
        while self.changes.len() > CHANGES_KEPT {
            self.changes.pop_front();
        }
    }

    /// The sets' events after place `since` (`set_changed`, oldest first), or `None` when
    /// some after it are no longer kept (or were before this start, or `since` is past the
    /// newest): read the sets again then.
    pub fn set_changes(&self, since: u64) -> Option<Vec<&Change>> {
        if since > self.seq || since < self.set_events_from {
            return None;
        }
        let from = self.set_events.partition_point(|c| c.seq <= since);
        Some(self.set_events.range(from..).collect())
    }

    /// Item `id` changed in a way the folder doesn't show (its facts read): told as a
    /// change.
    pub fn note_changed(&mut self, id: &str) {
        if self.items.contains_key(id) {
            self.note("changed", id);
        }
    }

    /// The place of the newest change.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// The changes after place `since`, the place now, and whether some after `since`
    /// are no longer kept (or were before this start: read the catalog again).
    pub fn changes(&self, since: u64) -> (Vec<Change>, u64, bool) {
        let oldest = self.changes.front().map_or(self.seq + 1, |c| c.seq);
        // (A place past the newest: another index, or this one started again: missed.)
        let missed = since > self.seq || (since < self.seq && since + 1 < oldest);
        (
            self.changes
                .iter()
                .filter(|c| c.seq > since)
                .cloned()
                .collect(),
            self.seq,
            missed,
        )
    }

    /// Every item.
    pub fn items(&self) -> impl Iterator<Item = &Entry> {
        self.items.values()
    }

    /// The item `id` (an alias: the item it answers as).
    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.items.get(self.resolve(id))
    }

    /// Whether `id` is an item here or in the trash, or an alias.
    pub(crate) fn known(&self, id: &str) -> bool {
        self.items.contains_key(id) || self.trash.contains_key(id) || self.aliases.contains_key(id)
    }

    /// The item at `path`.
    pub fn by_path(&self, path: &str) -> Option<&Entry> {
        let id = self.paths.get(path)?.first()?;
        self.items.get(id)
    }

    /// The item whose file is known to have this SHA-256, if any ([`Index::by_sha`]): not
    /// one just moved whose SHA-256 is still to be checked ([`Entry::unsettled`]). What
    /// goes by it may drop a file for one that is here already.
    pub(crate) fn holding_sha(&self, sha: &str) -> Option<&Entry> {
        self.shas
            .get(sha)?
            .iter()
            .filter_map(|id| self.items.get(id))
            .find(|e| !e.unsettled)
    }

    /// The item with this SHA-256, if any (of copies, the one with the lowest id).
    pub fn by_sha(&self, sha: &str) -> Option<&Entry> {
        let id = self.shas.get(sha)?.first()?;
        self.items.get(id)
    }
}
