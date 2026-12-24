//! Looking at the folders and taking in what was found; items' hashes, info, moves and marks.

use super::*;

/// At most this many items kept aside past [`GONE_KEPT_S`] and [`GONE_KEPT_MAX`] for files
/// still to be read (the oldest let go first).
const GONE_WAITED_MAX: usize = 10 * GONE_KEPT_MAX;

impl Index {
    /// Looks at the folder again: new files get ids (or keep that of the item they were,
    /// moved or renamed, where size, time and name say which), files gone are removed,
    /// rewritten ones lose their SHA-256 (worked out again). Says whether anything changed.
    pub fn rescan(&mut self) -> bool {
        match look(&self.dir, &self.roots) {
            Some(l) => self.apply(l, false),
            None => false,
        }
    }

    /// What [`look`] found taken in (as [`Index::rescan`]). `recheck`: the look was taken
    /// without the index held, so the index may have changed meanwhile (an upload placed,
    /// an item deleted, a folder indexed or dropped): an item not found is removed only if
    /// its file is gone now, a file found is added only if it is still there.
    pub fn apply(&mut self, look: Look, recheck: bool) -> bool {
        let Look {
            mut found,
            folders,
            recordings,
            unreachable,
        } = look;
        self.folders = folders;
        // (A folder indexed in place no longer: its files not taken in.)
        found.retain(|p, _| {
            !p.starts_with('@')
                || p[1..]
                    .split_once('/')
                    .is_some_and(|(n, _)| self.roots.contains_key(n))
        });
        // An indexed folder (or any folder, or file) out of reach now: its items kept as
        // they were, not removed for a share that is down a moment.
        for e in self.items.values() {
            if unreachable.iter().any(|u| out_of_reach(&e.path, u)) {
                found.insert(e.path.clone(), (e.size, e.mtime));
            }
        }
        // An archived item: its bytes in the library's bucket, not in its folder. Kept as
        // it is (a file put at its place since is not taken in while it is archived).
        for e in self.items.values().filter(|e| e.archived.is_some()) {
            found.insert(e.path.clone(), (e.size, e.mtime));
        }
        let here = |ix: &Index, path: &str| {
            ix.full(path).is_some_and(|f| {
                f.is_file()
                    || (crate::recording::item_path(path) && crate::recording::is_recording(&f))
            })
        };
        // An item's new kind, when the look found it another: a recording is one by its
        // place and its folder alone. (One out of reach: as it was.)
        let kind_now = |path: &str, kind: &str| -> Option<String> {
            let rec = recordings.contains(path);
            if rec == (kind == crate::recording::KIND)
                || unreachable.iter().any(|u| out_of_reach(path, u))
            {
                return None;
            }
            Some(if rec {
                crate::recording::KIND.to_owned()
            } else {
                kind_for(path)
            })
        };
        let mut changed = false;
        let now = idn_common::epoch::secs();
        self.let_go_of_gone(now);
        // Gone: their paths no longer there.
        let gone_ids: Vec<String> = self
            .items
            .values()
            .filter(|e| !found.contains_key(&e.path) && !(recheck && here(self, &e.path)))
            .map(|e| e.id.clone())
            .collect();
        let mut went: Vec<Entry> = gone_ids.iter().filter_map(|id| self.take(id)).collect();
        // (A file found that is gone again by now: not taken in.)
        if recheck {
            found.retain(|p, _| self.paths.contains_key(p) || here(self, p));
        }
        let mut known = self.recognised(&found, &recordings, &mut went);
        for (path, (size, mtime)) in found {
            // (By the path lookup kept with the items: a map of every item was made here
            // at each rescan.)
            let id = self.paths.get(&path).and_then(|ids| ids.first()).cloned();
            // (A file where a recording was, or the other way: its kind as found now.)
            if let Some(id) = &id
                && let Some(k) = self.items.get(id).and_then(|e| kind_now(&path, &e.kind))
            {
                if let Some(e) = self.items.get_mut(id) {
                    e.kind = k;
                }
                self.note("changed", id);
                changed = true;
            }
            if let Some(e) = id.and_then(|id| self.items.get_mut(&id)) {
                if (e.size, e.mtime) != (size, mtime) {
                    (e.size, e.mtime) = (size, mtime);
                    let id = e.id.clone();
                    if let Some(sha) = e.sha256.take() {
                        unlink(&mut self.shas, &sha, &id);
                    }
                    // (Rewritten in place: itself, never an item come back by its bytes.)
                    e.unsettled = false;
                    self.note("changed", &id);
                    changed = true;
                }
                continue;
            }
            if let Some((mut e, how)) = known.remove(&path) {
                // An item moved or renamed, or one a look found gone before, its file back.
                if let Some(k) = kind_now(&path, &e.kind) {
                    e.kind = k;
                }
                e.path = path;
                // (A recording from a copy: as much of it as is here by now. An archived
                // one: as it was with its sound files.)
                if e.archived.is_none() {
                    (e.size, e.mtime) = (size, mtime);
                }
                let id = e.id.clone();
                self.put(e);
                self.note(how, &id);
            } else {
                let id = new_id();
                let mut e = Entry::new(id.clone(), path, size, mtime);
                if let Some(k) = kind_now(&e.path, &e.kind) {
                    e.kind = k;
                }
                // (It may be one kept aside: its SHA-256 says. A recording has none.)
                e.unsettled = e.kind != crate::recording::KIND;
                self.put(e);
                self.note("added", &id);
            }
            changed = true;
        }
        // The rest gone (told in the order they were found gone), kept aside a while: a
        // file that comes back is that item again.
        for e in went {
            self.note("removed", &e.id);
            self.gone.push_back((e, now, false));
            changed = true;
        }
        self.trim_gone();
        changed
    }

    /// How long an item whose file went away is kept aside ([`GONE_KEPT_S`]); 0: that.
    pub fn set_gone_kept_s(&mut self, s: u64) {
        self.gone_kept_s = s;
    }

    /// The most items kept aside: over [`GONE_KEPT_MAX`], the oldest let go first. Those
    /// expected back from a copy are not counted, nor let go of so: a restore of more files
    /// than that still finds each of its items. Those a file still to be read may be
    /// ([`waited_for`]) are counted on their own, up to [`GONE_WAITED_MAX`].
    fn trim_gone(&mut self) {
        if self.gone.len() <= GONE_KEPT_MAX {
            return;
        }
        let sizes = self.sizes_to_read();
        let (mut waited, mut others) = (0usize, 0usize);
        for (e, _, back) in &self.gone {
            if *back {
                continue;
            }
            if waited_for(e, &sizes) {
                waited += 1;
            } else {
                others += 1;
            }
        }
        let mut waited_over = waited.saturating_sub(GONE_WAITED_MAX);
        let mut others_over = others.saturating_sub(GONE_KEPT_MAX);
        if waited_over + others_over == 0 {
            return;
        }
        self.gone.retain(|(e, _, back)| {
            if *back {
                return true;
            }
            let over = if waited_for(e, &sizes) {
                &mut waited_over
            } else {
                &mut others_over
            };
            if *over == 0 {
                return true;
            }
            *over -= 1;
            false
        });
    }

    /// The sizes of the items whose files are still to be read to say which items they are
    /// ([`Entry::unsettled`]): new ones, and ones taken for moved (one of these that is
    /// another file may be an item kept aside too).
    fn sizes_to_read(&self) -> HashSet<u64> {
        self.items
            .values()
            .filter(|e| e.unsettled && e.kind != crate::recording::KIND && e.archived.is_none())
            .map(|e| e.size)
            .collect()
    }

    /// Items kept aside longer than [`Self::set_gone_kept_s`] let go of (at `now`), but not
    /// one a file still to be read may be ([`waited_for`]). (A library closed for days
    /// before its renamed files were read lost their ids, titles and sets.)
    pub(super) fn let_go_of_gone(&mut self, now: u64) {
        if self.gone.is_empty() {
            return;
        }
        let sizes = self.sizes_to_read();
        let keep = if self.gone_kept_s == 0 {
            GONE_KEPT_S
        } else {
            self.gone_kept_s
        };
        // (One expected back from a copy: for as long as a large restore may take.)
        self.gone.retain(|(e, at, back)| {
            let keep = if *back {
                keep.max(super::EXPECTED_KEPT_S)
            } else {
                keep
            };
            now.saturating_sub(*at) < keep || waited_for(e, &sizes)
        });
    }

    /// The items that files of `found` with no item yet are, by path, each with how it is
    /// told: of `went`, the items this look found gone (taken out of it), one moved or
    /// renamed (`changed`); or one kept aside, its file back (`added`).
    ///
    /// By size and time, and only where these say which: one item went, one file is new,
    /// and none kept aside has them too; or each of several is told by its file's name (a
    /// folder renamed). Where one file of them all can't be told, none is taken: each comes
    /// in as a new item, and is the item it was once its SHA-256 is known
    /// ([`Index::set_sha`]). (The first with the same size and time was taken: of files of
    /// one size written in one second, most got another's id, title and SHA-256.) One
    /// kept aside comes back at its own place, or elsewhere under its file's name.
    ///
    /// An item taken so with a SHA-256 has it checked ([`Entry::unsettled`]).
    fn recognised(
        &mut self,
        found: &BTreeMap<String, (u64, u64)>,
        recordings: &BTreeSet<String>,
        went: &mut Vec<Entry>,
    ) -> HashMap<String, (Entry, &'static str)> {
        let mut out = HashMap::new();
        if went.is_empty() && self.gone.is_empty() {
            return out;
        }
        let places: HashSet<String> = self.gone.iter().map(|(e, ..)| e.path.clone()).collect();
        let mut by_sight: HashMap<Sight, Vec<usize>> = HashMap::new();
        for (i, e) in went.iter().enumerate() {
            by_sight.entry(sight(e)).or_default().push(i);
        }
        let mut new: HashMap<Sight, Vec<&str>> = HashMap::new();
        for (path, &(size, mtime)) in found {
            if self.paths.contains_key(path) {
                continue;
            }
            let s = (size, mtime, recordings.contains(path));
            if places.contains(path)
                && let Some(e) = self.back_at_its_place(path, s, by_sight.contains_key(&s))
            {
                out.insert(path.clone(), (e, "added"));
                continue;
            }
            new.entry(s).or_default().push(path);
        }
        // Those kept aside of the same size and time as a new file (not the ones expected
        // back from a copy: at their own place only).
        let mut aside: HashMap<Sight, Vec<&Entry>> = HashMap::new();
        for (e, _, back) in &self.gone {
            let s = sight(e);
            if !*back && new.contains_key(&s) && !self.items.contains_key(&e.id) {
                aside.entry(s).or_default().push(e);
            }
        }
        // (Index in `went` → path, and id kept aside → path.)
        let mut moved: Vec<(usize, String)> = Vec::new();
        let mut back: HashMap<String, String> = HashMap::new();
        for (s, paths) in &new {
            let gone = by_sight.get(s).map(Vec::as_slice).unwrap_or_default();
            let others = aside.get(s).map(Vec::as_slice).unwrap_or_default();
            let names: Vec<&str> = others.iter().map(|e| name_in(&e.path)).collect();
            if gone.is_empty() {
                if !others.iter().any(|e| moved_unchecked(e))
                    && let Some(which) = one_to_one(&names, paths)
                {
                    for (i, path) in which.into_iter().zip(paths) {
                        back.insert(others[i].id.clone(), (*path).to_owned());
                    }
                }
                continue;
            }
            if let ([i], [path], true) = (gone, paths.as_slice(), others.is_empty()) {
                moved.push((*i, (*path).to_owned()));
                continue;
            }
            let went_names: Vec<&str> = gone.iter().map(|i| name_in(&went[*i].path)).collect();
            if !names.iter().any(|n| went_names.contains(n))
                && let Some(which) = one_to_one(&went_names, paths)
            {
                for (i, path) in which.into_iter().zip(paths) {
                    moved.push((gone[i], (*path).to_owned()));
                }
            }
        }
        drop(aside);
        if !moved.is_empty() {
            let mut all: Vec<Option<Entry>> = std::mem::take(went).into_iter().map(Some).collect();
            for (i, path) in moved {
                if let Some(mut e) = all[i].take() {
                    e.unsettled |= e.sha256.is_some();
                    out.insert(path, (e, "changed"));
                }
            }
            *went = all.into_iter().flatten().collect();
        }
        if !back.is_empty() {
            for (mut e, at, copy) in std::mem::take(&mut self.gone) {
                match back.remove(&e.id) {
                    Some(path) if !copy => {
                        e.unsettled |= e.sha256.is_some();
                        out.insert(path, (e, "added"));
                    }
                    _ => self.gone.push_back((e, at, copy)),
                }
            }
        }
        out
    }

    /// The item kept aside whose own place `path` is, for a file there now of size, time
    /// and kind `s`; taken out of those kept aside. One expected back from a copy first (a
    /// recording whatever its size and time: its files come one after the other). Else the
    /// only one that was there with that size and time, unless an item with them went away
    /// just now (`went_too`): the file may be that one, renamed. Never one whose id is an
    /// item now.
    fn back_at_its_place(&mut self, path: &str, s: Sight, went_too: bool) -> Option<Entry> {
        let there = |e: &Entry| e.path == path && !self.items.contains_key(&e.id);
        let expected = self.gone.iter().rposition(|(e, _, back)| {
            *back
                && there(e)
                && ((e.size, e.mtime) == (s.0, s.1) || (s.2 && e.kind == crate::recording::KIND))
        });
        if let Some(i) = expected {
            return self.gone.remove(i).map(|(e, ..)| e);
        }
        if went_too {
            return None;
        }
        let mut alike = 0;
        let mut at = Vec::new();
        for (i, (e, _, back)) in self.gone.iter().enumerate() {
            if !*back && sight(e) == s {
                alike += 1;
                if there(e) && !moved_unchecked(e) {
                    at.push(i);
                }
            }
        }
        let [i] = at[..] else {
            return None;
        };
        let (mut e, ..) = self.gone.remove(i)?;
        // (Another kept aside looks the same: the file may be that one, put here.)
        e.unsettled |= alike > 1 && e.sha256.is_some();
        Some(e)
    }

    /// The library's folders as last looked at ("Sunday", "Backgrounds/Easter"; not the
    /// indexed folders').
    pub fn folders(&self) -> &[String] {
        &self.folders
    }

    /// The library's folder and its indexed folders, for [`look`] taken without the index
    /// held.
    pub fn look_at(&self) -> (PathBuf, BTreeMap<String, Root>) {
        (self.dir.clone(), self.roots.clone())
    }

    /// Items whose SHA-256 is to be worked out: (id, path): those without one, and those
    /// whose SHA-256 is to be checked after a move ([`Entry::unsettled`]). Not recordings:
    /// a folder has none. In the order to do them: new files first, so that one that is
    /// an item kept aside is it again soon; the checks last, but those of a new file's size
    /// before it (one that fails gives an item back that the new file may be).
    pub fn unhashed(&self) -> Vec<(String, String)> {
        let left: Vec<&Entry> = self
            .items
            .values()
            .filter(|e| {
                (e.sha256.is_none() || e.unsettled)
                    && e.kind != crate::recording::KIND
                    && e.archived.is_none()
            })
            .collect();
        let new: HashSet<u64> = left
            .iter()
            .filter(|e| e.unsettled && e.sha256.is_none())
            .map(|e| e.size)
            .collect();
        let mut left: Vec<(u8, &Entry)> = left
            .into_iter()
            .map(|e| {
                let turn = match (e.sha256.is_some(), e.unsettled) {
                    (true, _) if new.contains(&e.size) => 0,
                    (false, true) => 1,
                    (false, false) => 2,
                    (true, _) => 3,
                };
                (turn, e)
            })
            .collect();
        left.sort_by_key(|(turn, _)| *turn);
        left.into_iter()
            .map(|(_, e)| (e.id.clone(), e.path.clone()))
            .collect()
    }

    /// Item `id`'s SHA-256, worked out for the file at size and time `(size, mtime)` (not
    /// taken if the file changed since). Another item with it already: this one is the
    /// same file again (a copy), kept as its own item.
    ///
    /// A file that came in after an item went away (kept aside, [`GONE_KEPT_S`]) with
    /// that item's SHA-256 is that item again (renamed among files of its size and time,
    /// or copied back with another time): its new id is removed and the old one added at
    /// its place. A new id something refers to by then (held in use, in a set) answers as
    /// the old one, and what people gave it meanwhile is the item's.
    ///
    /// An item taken for moved by its size and time whose file has another SHA-256 is not
    /// that file: it is kept aside, and the file is the item kept aside with its bytes, or
    /// a new one.
    pub fn set_sha(&mut self, id: &str, at: (u64, u64), sha: String) {
        let Some(e) = self.items.get(id) else {
            return;
        };
        if (e.size, e.mtime) != at || (e.sha256.is_some() && !e.unsettled) {
            return;
        }
        if e.sha256.as_deref() == Some(sha.as_str()) {
            // (Moved, as it was taken to be.)
            if let Some(e) = self.items.get_mut(id) {
                e.unsettled = false;
            }
            return;
        }
        if e.sha256.is_some() {
            let Some(other) = self.take(id) else {
                return;
            };
            let file = (other.path.clone(), at);
            self.note("removed", id);
            self.gone
                .push_back((other, idn_common::epoch::secs(), false));
            let (now, _) = self.put_by_bytes(file, &sha);
            self.note("added", &now);
            return;
        }
        let back = if e.unsettled {
            self.gone_with(&sha, &e.path)
        } else {
            None
        };
        if let Some(i) = back
            && let Some((mut old, ..)) = self.gone.remove(i)
            && let Some(new) = self.take(id)
        {
            let referred = self.referred_to(id);
            (old.size, old.mtime) = (new.size, new.mtime);
            (old.sha256, old.unsettled) = (Some(sha), false);
            given_meanwhile(&mut old, new);
            let old_id = old.id.clone();
            self.put(old);
            if referred {
                self.note("added", &old_id);
                for (a, _) in self.attachments_of(id) {
                    if let Some(mut x) = self.take(&a) {
                        x.attached_to = Some(old_id.clone());
                        self.put(x);
                        self.note("changed", &a);
                    }
                }
                self.answer_as(id, &old_id);
            } else {
                self.note("removed", id);
                self.note("added", &old_id);
            }
            return;
        }
        if let Some(e) = self.items.get_mut(id) {
            self.shas
                .entry(sha.clone())
                .or_default()
                .insert(id.to_owned());
            (e.sha256, e.unsettled) = (Some(sha), false);
            self.note("changed", id);
        }
    }

    /// The file at `file` (its path, its size and time), with no item, put among the items as
    /// the one its SHA-256 `sha` says: an item kept aside, else a new one. Its id, and
    /// whether it was kept aside. (Not told.)
    fn put_by_bytes(&mut self, file: (String, (u64, u64)), sha: &str) -> (String, bool) {
        let (path, (size, mtime)) = file;
        let old = self
            .gone_with(sha, &path)
            .and_then(|i| self.gone.remove(i))
            .map(|(old, ..)| old);
        let known = old.is_some();
        let mut e = old.unwrap_or_else(|| Entry::new(self.unused_id(), path.clone(), size, mtime));
        (e.path, e.size, e.mtime) = (path, size, mtime);
        (e.sha256, e.unsettled) = (Some(sha.to_owned()), false);
        let id = e.id.clone();
        self.put(e);
        (id, known)
    }

    /// The items whose files a check of the library reads ([`Index::put_right`]): those
    /// with a SHA-256 and a file here.
    pub(crate) fn to_check(&self) -> Vec<Checked> {
        self.items
            .values()
            .filter(|e| e.kind != crate::recording::KIND && e.archived.is_none())
            .filter_map(|e| {
                Some(Checked {
                    id: e.id.clone(),
                    path: e.path.clone(),
                    at: (e.size, e.mtime),
                    was: e.sha256.clone()?,
                    sha: String::new(),
                })
            })
            .collect()
    }

    /// Items that carry another file's SHA-256 put right, all at once: `wrong`, each with
    /// its file's own. All are taken out first; then each of their files is the item its
    /// bytes are, of those taken out or kept aside (its id, title, tags, programs' data and
    /// sets with it), else a new one. An item no file is found for stays kept aside. Holders'
    /// marks and sets go on naming the item, wherever its file is. One that changed since
    /// its file was read is passed over.
    pub(crate) fn put_right(&mut self, wrong: &[Checked]) -> Righted {
        let mut r = Righted::default();
        let now = idn_common::epoch::secs();
        let mut files = Vec::new();
        let mut taken: BTreeSet<&str> = BTreeSet::new();
        for x in wrong {
            let still = self.items.get(&x.id).is_some_and(|e| {
                x.is_still(e)
                    && (e.path == x.path || !e.unsettled)
                    && self
                        .full(&e.path)
                        .and_then(|f| std::fs::metadata(f).ok())
                        .is_some_and(|m| (m.len(), mtime_of(&m)) == x.at)
            });
            let Some(mut e) = still.then(|| self.take(&x.id)).flatten() else {
                r.skipped += 1;
                continue;
            };
            files.push((e.path.clone(), x));
            taken.insert(x.id.as_str());
            // (Its path is another file's: it comes back by its bytes only.)
            e.unsettled = true;
            self.gone.push_back((e, now, false));
        }
        for (path, x) in files {
            let (id, known) = self.put_by_bytes((path, x.at), &x.sha);
            if known {
                r.put_right += 1;
            } else {
                r.new_ids += 1;
            }
            // (One taken out and back at its own file; any other is here anew.)
            let how = if taken.contains(id.as_str()) {
                "changed"
            } else {
                "added"
            };
            self.note(how, &id);
            r.given.push(id);
        }
        for id in taken {
            if !self.items.contains_key(id) {
                self.note("removed", id);
                r.kept_aside += 1;
            }
        }
        r
    }

    /// Where among those kept aside the item with SHA-256 `sha` is, for a file at `path`:
    /// of several (copies), one with that file's name first, else the latest gone. Never
    /// one whose id is an item now.
    fn gone_with(&self, sha: &str, path: &str) -> Option<usize> {
        let fits = |g: &Entry| g.sha256.as_deref() == Some(sha) && !self.items.contains_key(&g.id);
        self.gone
            .iter()
            .rposition(|(g, ..)| fits(g) && name_in(&g.path) == name_in(path))
            .or_else(|| self.gone.iter().rposition(|(g, ..)| fits(g)))
    }

    /// Whether anything here refers to item `id`: a holder's mark, an alias, an item
    /// attached to it, a set.
    fn referred_to(&self, id: &str) -> bool {
        self.marks.values().any(|m| m.contains(id))
            || self.alias_of.contains_key(id)
            || self.attached.contains_key(id)
            || self.sets.values().any(|s| {
                s.items.iter().any(|i| i == id)
                    || s.entries.values().any(|x| x.item.as_deref() == Some(id))
            })
    }

    /// A file just put in the library (an upload, an import): its item, given its
    /// SHA-256 at once, and a font's names `font` as read from its file: the background
    /// never hashes it, so never reads them as it does for a file found in the folder.
    pub fn add(&mut self, path: &str, sha: String, font: Option<FontNames>) -> io::Result<Entry> {
        let full = self
            .full(path)
            .ok_or_else(|| idn_common::err::invalid_input("no such folder"))?;
        let m = std::fs::metadata(full)?;
        let mut e = Entry {
            sha256: Some(sha),
            ..Entry::new(new_id(), path.to_owned(), m.len(), mtime_of(&m))
        };
        if e.kind == "font" {
            e.font = font;
        }
        self.put(e.clone());
        self.note("added", &e.id);
        Ok(e)
    }

    /// Gives item `id` a title (empty: its file's name) and tags (empty ones dropped; at
    /// most [`MAX_TAGS`] of [`MAX_TAG`] characters, a title [`MAX_TITLE`]). Its entry now.
    pub fn set_info(&mut self, id: &str, title: &str, tags: &[String]) -> Result<Entry, String> {
        let id = &self.resolve(id).to_owned();
        let e = self.items.get_mut(id).ok_or("no such item")?;
        e.title = title.trim().chars().take(MAX_TITLE).collect();
        e.tags = tags
            .iter()
            .map(|t| t.trim().chars().take(MAX_TAG).collect::<String>())
            .filter(|t| !t.is_empty())
            .take(MAX_TAGS)
            .collect();
        let e = e.clone();
        self.note("changed", id);
        Ok(e)
    }

    /// Moves item `id` into folder `folder` ("" the library's top, `@NAME/…` an indexed
    /// folder with its write switch on; made if missing), its id kept: "NAME (2)" beside
    /// one of the same name. Refused while anyone holds it in use (a link playing it reads
    /// its old place) unless `confirm` types back its file's name or id, and for an item of
    /// an indexed folder read-only to the library. A recording stays in `Recordings/`
    /// (elsewhere it would be a folder of files), and isn't moved while being made. Its
    /// entry now.
    pub fn move_to(
        &mut self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
    ) -> Result<Entry, String> {
        let (into, folder) = self.folder_place(folder)?;
        let id = &self.resolve(id).to_owned();
        let e = self.items.get(id).cloned().ok_or("no such item")?;
        if !self.may_write(&e.path) {
            return Err(READ_ONLY_SHARE.to_owned() + ": move it there");
        }
        if e.kind == crate::recording::KIND {
            self.not_growing(&e)?;
            if folder != crate::recording::FOLDER {
                return Err(format!(
                    "a recording stays in {}/ (elsewhere it would be a folder of files)",
                    crate::recording::FOLDER
                ));
            }
        }
        let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
        let holders = self.holders(id);
        let typed = confirm.unwrap_or("").trim();
        if !holders.is_empty() && (typed.is_empty() || (typed != name && typed != id)) {
            return Err(format!(
                "in use by {} (moving it anyway needs its name ({name}) or id typed back)",
                holders.join(", ")
            ));
        }
        if e.path.rsplit_once('/').map_or("", |(f, _)| f) == folder {
            return Ok(e);
        }
        // An archived item: its place in the library changes, its object stays where it
        // is in the bucket (its key kept with it). An archived recording's folder (its
        // small files) moves as any recording's, below.
        let folder_here =
            e.kind == crate::recording::KIND && self.full(&e.path).is_some_and(|d| d.is_dir());
        if e.archived.is_some() && !folder_here {
            let path = self.free_path(&folder, &into, &name);
            let Some(mut e) = self.take(id) else {
                return Err("no such item".into());
            };
            e.path = path;
            self.put(e.clone());
            self.note("changed", id);
            return Ok(e);
        }
        std::fs::create_dir_all(&into).map_err(|x| x.to_string())?;
        let to = free_place(&into, &name);
        let from = self.full(&e.path).ok_or("no such folder")?;
        crate::merge::move_file(&from, &to).map_err(|x| x.to_string())?;
        let path = in_folder(&folder, &to);
        let Some(mut e) = self.take(id) else {
            return Err("no such item".into());
        };
        e.path = path;
        self.put(e.clone());
        self.note("changed", id);
        Ok(e)
    }

    /// A library path in folder `folder` (its place on disk `into`) for a file named
    /// `name`: itself, else "NAME (2).EXT"…, free on disk and among the items (an archived
    /// item's place has no file).
    pub(crate) fn free_path(&self, folder: &str, into: &Path, name: &str) -> String {
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
            _ => (name.to_owned(), String::new()),
        };
        (1..)
            .map(|n| {
                if n == 1 {
                    name.to_owned()
                } else {
                    format!("{stem} ({n}){ext}")
                }
            })
            .map(|f| (in_folder(folder, &into.join(&f)), into.join(&f)))
            .find(|(path, disk)| !self.paths.contains_key(path) && !disk.exists())
            .map(|(path, _)| path)
            .expect("a free name")
    }

    /// Who holds item `id` in use.
    pub fn holders(&self, id: &str) -> Vec<String> {
        let id = self.resolve(id);
        self.marks
            .iter()
            .filter(|(_, s)| s.contains(id))
            .map(|(h, _)| h.clone())
            .collect()
    }

    /// `holder`'s marks: `set` replaces them all (re-synced after a restart), `add` and
    /// `remove` change some. The holder's marks now.
    ///
    /// Bounded (any machine could grow them without end): only ids of items here, in the
    /// trash or kept aside are kept, at most [`MAX_MARKS`] a holder and [`MAX_HOLDERS`]
    /// holders. (Kept aside: its file may come back, and it is in use then. A holder that
    /// re-synced its marks meanwhile lost that one.)
    pub fn mark(&mut self, holder: &str, how: &str, ids: &[String]) -> Result<usize, String> {
        if holder.is_empty() || holder.len() > MAX_HOLDER_NAME {
            return Err(format!(
                "holder: a name of up to {MAX_HOLDER_NAME} characters"
            ));
        }
        if !self.marks.contains_key(holder) && self.marks.len() >= MAX_HOLDERS && how != "remove" {
            return Err(format!("at most {MAX_HOLDERS} holders"));
        }
        // (An alias marks the item it answers as.)
        let aside: HashSet<&str> = self.gone.iter().map(|(e, ..)| e.id.as_str()).collect();
        let known: Vec<String> = ids
            .iter()
            .map(|id| self.resolve(id))
            .filter(|id| {
                self.items.contains_key(*id) || self.trash.contains_key(*id) || aside.contains(id)
            })
            .map(str::to_owned)
            .collect();
        // Checked before the holder is made (a refused request left an
        // empty holder, and 256 of them shut real holders out).
        let room = {
            let empty = BTreeSet::new();
            let set = self.marks.get(holder).unwrap_or(&empty);
            set.len() + known.iter().filter(|i| !set.contains(*i)).count() <= MAX_MARKS
        };
        match how {
            "set" if known.len() > MAX_MARKS => {
                return Err(format!("at most {MAX_MARKS} marks a holder"));
            }
            "add" if !room => return Err(format!("at most {MAX_MARKS} marks a holder")),
            "set" | "add" | "remove" => {}
            _ => return Err("how: set, add or remove".into()),
        }
        let set = self.marks.entry(holder.to_owned()).or_default();
        match how {
            "set" => *set = known.into_iter().collect(),
            "add" => set.extend(known),
            _ => {
                for id in ids {
                    set.remove(id);
                }
                for id in &known {
                    set.remove(id);
                }
            }
        }
        let n = set.len();
        if n == 0 {
            self.marks.remove(holder);
        }
        Ok(n)
    }

    /// The items `holder` holds in use (by id, in order); none: not a holder.
    pub fn marked_by(&self, holder: &str) -> Vec<String> {
        self.marks
            .get(holder)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The file of library path `path`: in the library's folder, or (`@NAME/…`) in an
    /// indexed folder.
    pub fn full(&self, path: &str) -> Option<PathBuf> {
        match path.strip_prefix('@') {
            Some(rest) => {
                let (name, rel) = rest.split_once('/')?;
                Some(self.roots.get(name)?.path.join(rel))
            }
            None => Some(self.dir.join(path)),
        }
    }
}

/// An item whose file a check of the library read ([`Index::put_right`]).
#[derive(Debug, Clone)]
pub(crate) struct Checked {
    pub(crate) id: String,
    pub(crate) path: String,
    /// The file's size and time.
    pub(crate) at: (u64, u64),
    /// The SHA-256 the item has.
    pub(crate) was: String,
    /// The file's own, once read.
    pub(crate) sha: String,
}

impl Checked {
    /// Whether item `e` is as it was when the check began (moved or not).
    pub(crate) fn is_still(&self, e: &Entry) -> bool {
        (e.size, e.mtime) == self.at
            && e.sha256.as_deref() == Some(self.was.as_str())
            && e.archived.is_none()
    }
}

/// What [`Index::put_right`] did.
#[derive(Debug, Default)]
pub(crate) struct Righted {
    /// Files given the item their bytes are.
    pub(crate) put_right: u64,
    /// Files no item was found for: new ones.
    pub(crate) new_ids: u64,
    /// Items no file was found for.
    pub(crate) kept_aside: u64,
    /// Files changed since they were read.
    pub(crate) skipped: u64,
    /// The ids those files have now.
    pub(crate) given: Vec<String>,
}

/// What a file or an item looks like without its bytes read: its size, its time, and
/// whether it is a recording.
type Sight = (u64, u64, bool);

fn sight(e: &Entry) -> Sight {
    (e.size, e.mtime, e.kind == crate::recording::KIND)
}

/// Whether `e` was taken for moved, and its SHA-256 is not checked yet: its path may be
/// another file's.
fn moved_unchecked(e: &Entry) -> bool {
    e.unsettled && e.sha256.is_some()
}

/// Whether item `e`, kept aside, may be one of the files still to be read, of sizes
/// `sizes`: it has a SHA-256 to be known by, and one of those sizes.
fn waited_for(e: &Entry, sizes: &HashSet<u64>) -> bool {
    e.sha256.is_some() && sizes.contains(&e.size)
}

/// The file's name in library path `path`.
fn name_in(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Which of `names` (files' names) each of `paths` has, when that pairs all of both one to
/// one.
fn one_to_one(names: &[&str], paths: &[&str]) -> Option<Vec<usize>> {
    let mut at: HashMap<&str, usize> = names.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    if at.len() != names.len() || names.len() != paths.len() {
        return None;
    }
    paths.iter().map(|p| at.remove(name_in(p))).collect()
}

/// `old`, an item come back at the place of `new`, given what people and programs gave
/// `new` while it stood for it.
fn given_meanwhile(old: &mut Entry, new: Entry) {
    old.path = new.path;
    if !new.title.is_empty() {
        old.title = new.title;
    }
    if !new.tags.is_empty() {
        old.tags = new.tags;
    }
    old.data.extend(new.data);
    if new.attached_to.is_some() {
        (old.attached_to, old.role) = (new.attached_to, new.role);
    }
    old.used = old.used.max(new.used);
    old.pinned |= new.pinned;
    old.protected = new.protected.or(old.protected.take());
}

/// What a look at the library's folders found ([`look`], [`Index::apply`]).
#[derive(Debug, Default)]
pub struct Look {
    /// Path → (size, time) of every media file.
    pub(super) found: BTreeMap<String, (u64, u64)>,
    /// The library's folders.
    pub(super) folders: Vec<String>,
    /// The recordings among `found`: folders, each one item ([`crate::recording`]).
    pub(super) recordings: BTreeSet<String>,
    /// What was out of reach: a folder as `FOLDER/` (an indexed one `@NAME/`; the
    /// library's own as an empty path), a file as its path ([`out_of_reach`]).
    pub(super) unreachable: Vec<String>,
}

/// Whether the item at `path` is in `u`, a part of the library out of reach ([`Look`]):
/// `u` itself, or under it when it is a folder.
pub(super) fn out_of_reach(path: &str, u: &str) -> bool {
    path == u || ((u.is_empty() || u.ends_with('/')) && path.starts_with(u))
}

impl Look {
    /// The library's folders it found ("Sunday", "Backgrounds/Easter").
    pub fn folders(&self) -> &[String] {
        &self.folders
    }
}

/// Looks at the library's folder `dir` and its indexed folders `roots` (no index held:
/// a big folder or a slow share takes a while). None when the library's own folder is out
/// of reach (a drive not mounted yet): nothing changed then, not every item gone (their
/// ids and marks would be lost).
pub fn look(dir: &Path, roots: &BTreeMap<String, Root>) -> Option<Look> {
    if !dir.is_dir() {
        return None;
    }
    let mut l = Look::default();
    walk(
        dir,
        dir,
        &mut l.found,
        Some((&mut l.folders, &mut l.recordings)),
        "",
        &mut l.unreachable,
        crate::filekinds::OWN_FOLDER_ALL_FILES,
    );
    for (name, root) in roots {
        let all = root.all_files;
        let root = &root.path;
        // (One with nothing in it at all is taken for a share not mounted, an empty mount
        // point, rather than for every file deleted: its items are kept as they were.)
        if !root.is_dir() || empty_dir(root) {
            l.unreachable.push(format!("@{name}/"));
            continue;
        }
        let mut here = BTreeMap::new();
        let prefix = format!("@{name}/");
        walk(
            root,
            root,
            &mut here,
            None,
            &prefix,
            &mut l.unreachable,
            all,
        );
        l.found
            .extend(here.into_iter().map(|(p, v)| (format!("@{name}/{p}"), v)));
    }
    l.folders.sort();
    Some(l)
}

/// The library's files under `at` (shown names only; not the metadata folder; media only
/// unless `all_files`, [`crate::filekinds::taken`]): path → (size, time); its folders
/// and its recordings into `own` when given (the library's own folder: a recording, a
/// folder in `Recordings/` with a `session.json`, is one entry with its folder's bytes
/// and newest time, nothing in it looked at). (Links are not followed.)
/// What can't be read now goes into `unreachable`, each path after `prefix` ([`Look`]):
/// a folder that failed to list was taken as empty, and every item in it removed with
/// its id, for a share's error of a moment.
pub(super) fn walk(
    root: &Path,
    at: &Path,
    out: &mut BTreeMap<String, (u64, u64)>,
    mut own: Option<(&mut Vec<String>, &mut BTreeSet<String>)>,
    prefix: &str,
    unreachable: &mut Vec<String>,
    all_files: bool,
) {
    let this = match rel(root, at) {
        Some(p) => format!("{prefix}{p}/"),
        None => prefix.to_owned(),
    };
    let Ok(rd) = std::fs::read_dir(at) else {
        unreachable.push(this);
        return;
    };
    for e in rd {
        let Ok(e) = e else {
            // (Which entry is unknown: the whole folder kept.)
            unreachable.push(this.clone());
            continue;
        };
        let name = e.file_name().to_string_lossy().into_owned();
        if !crate::filekinds::shown_name(&name) {
            continue;
        }
        let Ok(m) = e.metadata() else {
            // (A file or a folder: kept as either.)
            if let Some(p) = rel(root, &e.path()) {
                unreachable.push(format!("{prefix}{p}"));
                unreachable.push(format!("{prefix}{p}/"));
            }
            continue;
        };
        if m.is_dir() {
            if let Some((f, recs)) = own.as_mut()
                && let Some(p) = rel(root, &e.path())
            {
                if crate::recording::item_path(&p) && crate::recording::is_recording(&e.path()) {
                    match crate::recording::stat(&e.path()) {
                        Ok(st) => {
                            out.insert(p.clone(), st);
                        }
                        Err(_) => unreachable.push(p.clone()),
                    }
                    recs.insert(p);
                    continue;
                }
                f.push(p);
            }
            walk(
                root,
                &e.path(),
                out,
                own.as_mut().map(|(f, r)| (&mut **f, &mut **r)),
                prefix,
                unreachable,
                all_files,
            );
        } else if m.is_file()
            && crate::filekinds::taken(&name, all_files)
            && let Some(p) = rel(root, &e.path())
        {
            out.insert(p, (m.len(), mtime_of(&m)));
        }
    }
}

/// The SHA-256 of the file at `path` (64 hex digits), read at most `bytes_per_s` (0: as
/// fast as it goes): background hashing must not stall a disk others use.
pub fn sha256_of(path: &Path, bytes_per_s: u64) -> io::Result<String> {
    sha256_of_until(
        path,
        bytes_per_s,
        &std::sync::atomic::AtomicBool::new(false),
    )
}

/// [`sha256_of`], given up (`Interrupted`) once `stop` is set: the library stopping
/// doesn't wait for a big file's hash.
pub fn sha256_of_until(
    path: &Path,
    bytes_per_s: u64,
    stop: &std::sync::atomic::AtomicBool,
) -> io::Result<String> {
    sha256_paced(path, bytes_per_s, &|| {
        stop.load(std::sync::atomic::Ordering::Relaxed)
    })
}

/// [`sha256_of`], given up (`Interrupted`) once `stopped` says so.
pub(crate) fn sha256_paced(
    path: &Path,
    bytes_per_s: u64,
    stopped: &dyn Fn() -> bool,
) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let start = std::time::Instant::now();
    let mut done = 0u64;
    loop {
        if stopped() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        done += n as u64;
        if bytes_per_s > 0 {
            let due = std::time::Duration::from_secs_f64(done as f64 / bytes_per_s as f64);
            if let Some(wait) = due.checked_sub(start.elapsed()) {
                std::thread::sleep(wait.min(std::time::Duration::from_millis(200)));
            }
        }
    }
    Ok(idn_common::hex::hex(&h.finalize()))
}
