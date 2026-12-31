//! Looking at the folders and taking in what was found; items' hashes, info, moves and marks.

use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// At most this many items kept aside past [`GONE_KEPT_S`] and [`GONE_KEPT_MAX`] for files
/// still to be read (the oldest let go first).
const GONE_WAITED_MAX: usize = 10 * GONE_KEPT_MAX;

/// How long (seconds) a file with other bytes at an archived item's place must have been left as
/// it is to be taken for another file, not the item's own still being copied there.
const SETTLED_S: u64 = 60;

impl Index {
    /// Looks at the folder again: new files get ids (or keep that of the item they were,
    /// moved or renamed, where size, time and name say which), files gone are removed,
    /// rewritten ones lose their SHA-256 (worked out again). Says whether anything changed.
    /// Nothing does while the folder isn't the one this index is of
    /// ([`folder_now`](Self::folder_now)).
    pub fn rescan(&mut self) -> bool {
        if !self.folder_is_same() {
            return false;
        }
        // (A library's server asked them before, with its index let go.)
        if !self.shares_apart {
            self.ask_roots();
        }
        let (dir, roots) = self.look_at();
        let Some(mut l) = look_until(&dir, &roots, &self.outs(), &self.stop) else {
            return false;
        };
        l.read_ends(self.ends_to_read(&l), &roots);
        self.apply(l, false)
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
            mut ends,
            others,
            growing,
            mounts,
        } = look;
        self.folders = folders;
        // (First: one let go of may be an item again, only in the bucket.)
        let now = idn_common::epoch::secs();
        self.let_go_of_gone(now);
        // (A folder indexed in place no longer: its files not taken in.)
        found.retain(|p, _| {
            !p.starts_with('@')
                || p[1..]
                    .split_once('/')
                    .is_some_and(|(n, _)| self.roots.contains_key(n))
        });
        let mut changed = self.make_way(&found, &others);
        // (Items with a copy in the bucket whose files this look found: which disk each is on
        // is kept with the copy.)
        let with_copy: Vec<String> = self
            .items
            .values()
            .filter(|e| e.copy.is_some() && found.contains_key(&e.path))
            .map(|e| e.id.clone())
            .collect();
        for (name, m) in mounts {
            if let Some(r) = self.roots.get_mut(&name).filter(|r| r.mount.is_none()) {
                r.mount = Some(m);
                changed = true;
            }
        }
        // An indexed folder (or any folder, or file) out of reach now: its items kept as
        // they were, not removed for a share that is down a moment.
        for e in self.items.values() {
            if unreachable.iter().any(|u| out_of_reach(&e.path, u)) {
                found.insert(e.path.clone(), (e.size, e.mtime));
            }
        }
        // An archived item: its bytes in the library's bucket, not in its folder. Kept as
        // it is. (A file still at its place has its size, and may be its own: not taken in
        // until its SHA-256 is known, [`Index::at_archived_places`].)
        for e in self.items.values().filter(|e| e.archived.is_some()) {
            found.insert(e.path.clone(), (e.size, e.mtime));
        }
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
        // Gone: their paths no longer there.
        let missing: Vec<&Entry> = self
            .items
            .values()
            .filter(|e| !found.contains_key(&e.path))
            .collect();
        // (One whose indexed folder doesn't answer isn't known to be: kept.)
        let there = self.here_now(missing.iter().filter(|_| recheck).map(|e| &e.path));
        let gone_ids: Vec<String> = missing
            .into_iter()
            .filter(|e| there.get(&e.path).is_none_or(|t| *t == Some(false)))
            .map(|e| e.id.clone())
            .collect();
        let mut went: Vec<Entry> = gone_ids.iter().filter_map(|id| self.take(id)).collect();
        // (A file found that is gone again by now: not taken in.)
        if recheck {
            let new = found.keys().filter(|p| !self.paths.contains_key(*p));
            let there = self.here_now(new);
            found.retain(|p, _| there.get(p).is_none_or(|t| *t == Some(true)));
        }
        // (A file of the size and time of one that went may be that one, put in its place:
        // an item that kept the id by them, and whose title it would keep.)
        if !went.is_empty() {
            let sights: HashSet<Sight> = went.iter().map(sight).collect();
            for e in self.items.values_mut() {
                e.sha_here &= !sights.contains(&sight(e));
            }
        }
        let mut known = self.recognised(&found, &recordings, &ends, &mut went);
        // (Recordings with a copy in the bucket whose folders changed.)
        let mut to_look_at = Vec::new();
        for (path, (size, mtime)) in found {
            // (By the path lookup kept with the items: a map of every item was made here
            // at each rescan.)
            let id = self.paths.get(&path).and_then(|ids| ids.first()).cloned();
            // (A file where a recording was, or the other way: its kind as found now.)
            if let Some(id) = &id
                && let Some(k) = self
                    .items
                    .get(id)
                    // (A recording only in the bucket may have no folder here.)
                    .filter(|e| e.archived.is_none())
                    .and_then(|e| kind_now(&path, &e.kind))
            {
                if let Some(e) = self.items.get_mut(id) {
                    e.kind = k;
                    e.ends = None;
                }
                self.note("changed", id);
                changed = true;
            }
            if let Some(e) = id.and_then(|id| self.items.get_mut(&id)) {
                if (e.size, e.mtime) != (size, mtime) {
                    // (Only its time is another, and the bucket has a copy of it: it is read
                    // before anything is said of either.)
                    if e.size == size
                        && e.copy.is_some()
                        && e.kind != crate::recording::KIND
                        && e.copy_is_its_own()
                    {
                        e.mtime = mtime;
                        (e.unsettled, e.sha_here) = (true, false);
                        let id = e.id.clone();
                        self.note("changed", &id);
                        changed = true;
                        continue;
                    }
                    (e.size, e.mtime) = (size, mtime);
                    e.ends = None;
                    let id = e.id.clone();
                    if let Some(sha) = e.sha256.take() {
                        unlink(&mut self.shas, &sha, &id);
                    }
                    // (Rewritten in place: itself, never an item come back by its bytes.)
                    (e.unsettled, e.sha_here) = (false, false);
                    // (Nor is its copy in the bucket of these bytes.)
                    self.drop_stale_copy(&id);
                    self.note("changed", &id);
                    if recordings.contains(&path) {
                        to_look_at.push(id);
                    }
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
                    if (e.size, e.mtime) != (size, mtime) {
                        e.ends = None;
                    }
                    (e.size, e.mtime) = (size, mtime);
                }
                let id = e.id.clone();
                self.put(e);
                self.drop_stale_copy(&id);
                self.note(how, &id);
            } else {
                let id = new_id();
                let seen = ends.remove(&path);
                let mut e = Entry::new(id.clone(), path, size, mtime);
                e.ends = seen;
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
            // (One with a copy in the bucket isn't lost: only there now; as it was while its
            // disk is away, or it can't be told.)
            if e.copy.is_some() {
                if self.known_gone(&e) {
                    self.put_as_cloud(e);
                    changed = true;
                } else {
                    self.put(e);
                }
                continue;
            }
            self.note("removed", &e.id);
            self.gone.push_back((e, now, false));
            changed = true;
        }
        // (One whose sound is gone from its folder: only in the bucket now, as any item.)
        for id in to_look_at {
            let gone = self.items.get(&id).is_some_and(|e| {
                e.copy.is_some() && e.kind == crate::recording::KIND && self.known_gone(e)
            });
            if gone && let Some(e) = self.take(&id) {
                self.put_as_cloud(e);
            }
        }
        changed |= self.note_disks(&with_copy);
        self.trim_gone();
        // A recording in one file begun, or written whole: what is worked out of its file
        // waits for that, and so do those who show it.
        if growing != self.growing {
            let ids: Vec<String> = growing
                .symmetric_difference(&self.growing)
                .filter_map(|p| self.paths.get(p)?.first().cloned())
                .collect();
            for id in ids {
                self.note("changed", &id);
                changed = true;
            }
            self.growing = growing;
        }
        changed
    }

    /// Whether the file or recording of each of the library paths `paths` is at its place now;
    /// `None`: its indexed folder doesn't answer. (Those of one folder in one step.)
    fn here_now<'a>(
        &self,
        paths: impl Iterator<Item = &'a String>,
    ) -> HashMap<String, Option<bool>> {
        let mut out = HashMap::new();
        let mut on_shares: BTreeMap<&str, Vec<(String, PathBuf)>> = BTreeMap::new();
        for path in paths {
            let share = path.strip_prefix('@').and_then(|p| p.split_once('/'));
            match (self.full(path), share) {
                (None, _) => {
                    out.insert(path.clone(), Some(false));
                }
                (Some(f), Some((n, _))) => {
                    on_shares.entry(n).or_default().push((path.clone(), f));
                }
                (Some(f), None) => {
                    let here = f.is_file()
                        || (crate::recording::item_path(path)
                            && crate::recording::is_recording(&f));
                    out.insert(path.clone(), Some(here));
                }
            }
        }
        for (name, files) in on_shares {
            let Some(root) = self.roots.get(name) else {
                continue;
            };
            let asked: Vec<String> = files.iter().map(|(p, _)| p.clone()).collect();
            let look = move || {
                let one = |(p, f): (String, PathBuf)| {
                    reach::tick();
                    (p, Some(f.is_file()))
                };
                Ok(files.into_iter().map(one).collect::<Vec<_>>())
            };
            match self.reached(&[&root.path], look) {
                Ok(there) => out.extend(there),
                Err(_) => out.extend(asked.into_iter().map(|p| (p, None))),
            }
        }
        out
    }

    /// The archived items whose place something else has now, each given a free place beside
    /// it ("NAME (2).EXT", as [`free_place_for`](Self::free_place_for) gives): a file with
    /// other bytes, a folder, or one whose name differs only in case where that is the same
    /// place. `found`: the files a look found; `others`: those at an archived item's place
    /// read to have other bytes than it, each as it was then. Such an item keeps its id and
    /// all it has, its object too: that may be the only one with its bytes, so nothing found
    /// in the folder lets go of it. The file is a new item.
    ///
    /// A file with other bytes only once it was left as it is for [`SETTLED_S`]: the item's
    /// own, copied back by hand, has other bytes until it is whole. (Taken in at the first
    /// look, it was a second item with the archived one's bytes.) One of the item's size that
    /// was not read is left for the look that has.
    ///
    /// Not recordings: the folder at one's place is its own. Whether any was moved.
    fn make_way(
        &mut self,
        found: &BTreeMap<String, (u64, u64)>,
        others: &HashMap<String, (u64, u64)>,
    ) -> bool {
        let mut lower: Option<HashSet<String>> = None;
        let mut taken = Vec::new();
        let now = idn_common::epoch::secs();
        for e in self.items.values() {
            if e.archived.is_none() || e.kind == crate::recording::KIND {
                continue;
            }
            let file = found.contains_key(&e.path);
            if !file && self.folders.binary_search(&e.path).is_err() {
                let lower = lower.get_or_insert_with(|| {
                    found
                        .keys()
                        .chain(self.folders.iter())
                        .map(|p| p.to_lowercase())
                        .collect()
                });
                if !lower.contains(&e.path.to_lowercase()) {
                    continue;
                }
            }
            // (Asked of the disk: the look may be older than the archiving, and only the
            // disk knows whether case tells two names apart.)
            let Some(m) = self.full(&e.path).and_then(|f| self.seen(&f).ok()?) else {
                continue;
            };
            let at = (m.len(), mtime_of(&m));
            let may_be_its_own = file
                && m.is_file()
                && at.0 == e.size
                && e.sha256.is_some()
                && others.get(&e.path) != Some(&at);
            let settled = !file || !m.is_file() || now.abs_diff(at.1) >= SETTLED_S;
            if !may_be_its_own && settled {
                taken.push(e.id.clone());
            }
        }
        let mut moved = false;
        for id in taken {
            let to = self
                .items
                .get(&id)
                .and_then(|e| self.free_place_for(&e.path));
            let Some(to) = to else {
                continue;
            };
            let Some(mut e) = self.take(&id) else {
                continue;
            };
            idn_open_protocol::log::log(&format!(
                "library: {}: something else is at this archived item's place now: the item ({id}) is listed as {to}",
                e.path
            ));
            e.path = to;
            self.put(e);
            self.note("changed", &id);
            moved = true;
        }
        moved
    }

    /// The files of `look` at an archived item's place that have the item's size, each with
    /// where it is: read whole before the look is taken in (it needs no index held), to say
    /// whether it is the item's own file, put back by hand ([`Index::back_by_hand`]), or
    /// another ([`Look::another_at`]).
    pub(crate) fn at_archived_places(&self, look: &Look) -> Vec<(Checked, PathBuf)> {
        self.items
            .values()
            .filter(|e| e.archived.is_some() && e.kind != crate::recording::KIND)
            .filter_map(|e| {
                let at = *look.found.get(&e.path)?;
                if at.0 != e.size || look.recordings.contains(&e.path) {
                    return None;
                }
                let of = Checked {
                    id: e.id.clone(),
                    path: e.path.clone(),
                    at,
                    was: e.sha256.clone()?,
                    sha: String::new(),
                };
                Some((of, self.full(&e.path)?))
            })
            .collect()
    }

    /// The file of `x`, read to have the bytes of the archived item at its place, is that
    /// item's again: in both places, nothing fetched. `false` when the item or the file changed
    /// since.
    pub(crate) fn back_by_hand(&mut self, x: &Checked) -> bool {
        let Some(e) = self.items.get(&x.id).filter(|e| e.archived.is_some()) else {
            return false;
        };
        let same = e.path == x.path && e.size == x.at.0 && e.sha256.as_ref() == Some(&x.was);
        let there = self
            .full(&x.path)
            .and_then(|f| self.seen(&f).ok()?)
            .is_some_and(|m| m.is_file() && (m.len(), mtime_of(&m)) == x.at);
        if !same || !there || !self.back_as_both(&x.id, x.at.1) {
            return false;
        }
        idn_open_protocol::log::log(&format!(
            "library: {}: this archived item's own file is at its place again: the item ({}) is in both places",
            x.path, x.id
        ));
        true
    }

    /// Item `id` archived no more: its file, read to have its bytes, is at its place with
    /// the time `mtime`. Told as `restored`.
    pub(crate) fn back_from_archive(&mut self, id: &str, mtime: u64) {
        if let Some(e) = self.items.get_mut(id) {
            e.archived = None;
            e.mtime = mtime;
            // (A recording has no SHA-256.)
            if e.kind != crate::recording::KIND {
                (e.unsettled, e.sha_here) = (false, true);
            }
            e.rev += 1;
            // (Read now: the rule leaves it for its days again.)
            e.used = idn_common::epoch::secs();
        }
        self.tell("restored", id, None);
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
        let mut let_go = Vec::new();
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
            let_go.extend(e.copy.is_some().then(|| e.clone()));
            false
        });
        for e in let_go {
            self.let_go_of(e);
        }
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
        let mut let_go = Vec::new();
        self.gone.retain(|(e, at, back)| {
            let keep = if *back {
                keep.max(super::EXPECTED_KEPT_S)
            } else {
                keep
            };
            let stays = now.saturating_sub(*at) < keep || waited_for(e, &sizes);
            if !stays && e.copy.is_some() {
                let_go.push(e.clone());
            }
            stays
        });
        for e in let_go {
            self.let_go_of(e);
        }
    }

    /// The disk each of the items `ids` has its file on now kept with its copy in the bucket
    /// ([`Archived::disk`]). Whether any is another than was known.
    fn note_disks(&mut self, ids: &[String]) -> bool {
        let mut seen: HashMap<String, Option<OnDisk>> = HashMap::new();
        let mut any = false;
        for id in ids {
            let Some(e) = self.items.get(id).filter(|e| e.copy.is_some()) else {
                continue;
            };
            let recording = e.kind == crate::recording::KIND;
            let folder = if recording {
                e.path.clone()
            } else {
                e.path.rsplit_once('/').map_or("", |(f, _)| f).to_owned()
            };
            let now = match seen.get(&folder) {
                Some(d) => d.clone(),
                None => {
                    let d = self.disk_of(&folder);
                    seen.insert(folder, d.clone());
                    d
                }
            };
            if let Some(a) = self.items.get_mut(id).and_then(|e| e.copy.as_mut())
                && now.is_some()
                && a.disk != now
            {
                a.disk = now;
                any = true;
            }
        }
        any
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
    /// An item taken so with a SHA-256 has it checked ([`Entry::unsettled`]). One without is
    /// not taken when its file's ends were other ones ([`another_file`]; `ends`: those of
    /// the files found): nothing would find the mistake later.
    fn recognised(
        &mut self,
        found: &BTreeMap<String, (u64, u64)>,
        recordings: &BTreeSet<String>,
        ends: &HashMap<String, String>,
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
                && let Some(e) = self.back_at_its_place(path, s, by_sight.contains_key(&s), ends)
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
                        if !another_file(others[i], path, ends) {
                            back.insert(others[i].id.clone(), (*path).to_owned());
                        }
                    }
                }
                continue;
            }
            if let ([i], [path], true) = (gone, paths.as_slice(), others.is_empty()) {
                if !another_file(&went[*i], path, ends) {
                    moved.push((*i, (*path).to_owned()));
                }
                continue;
            }
            let went_names: Vec<&str> = gone.iter().map(|i| name_in(&went[*i].path)).collect();
            if !names.iter().any(|n| went_names.contains(n))
                && let Some(which) = one_to_one(&went_names, paths)
            {
                for (i, path) in which.into_iter().zip(paths) {
                    if !another_file(&went[gone[i]], path, ends) {
                        moved.push((gone[i], (*path).to_owned()));
                    }
                }
            }
        }
        drop(aside);
        if !moved.is_empty() {
            let mut all: Vec<Option<Entry>> = std::mem::take(went).into_iter().map(Some).collect();
            for (i, path) in moved {
                if let Some(mut e) = all[i].take() {
                    e.unsettled |= e.sha256.is_some();
                    e.sha_here = false;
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
                        e.sha_here = false;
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
    /// item now, nor one whose file's ends were other ones (`ends`: [`another_file`]).
    fn back_at_its_place(
        &mut self,
        path: &str,
        s: Sight,
        went_too: bool,
        ends: &HashMap<String, String>,
    ) -> Option<Entry> {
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
                if there(e) && !moved_unchecked(e) && !another_file(e, path, ends) {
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
        e.sha_here = false;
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

    /// The files of `look` whose ends are to be read before it is taken in
    /// ([`Look::read_ends`]; it needs no index held): each new one that looks like an item
    /// with no SHA-256 that is gone, and the first [`NEW_ENDS`] others that are new (the
    /// rest in the background, [`Index::without_ends`]).
    pub(crate) fn ends_to_read(&self, look: &Look) -> Vec<EndsOf> {
        let left = self
            .items
            .values()
            .filter(|e| !look.found.contains_key(&e.path));
        let aside = self.gone.iter().filter(|(_, _, back)| !*back);
        let gone: HashSet<Sight> = left
            .chain(aside.map(|(e, ..)| e))
            .filter(|e| e.sha256.is_none() && e.ends.is_some())
            .map(sight)
            .collect();
        let mut room = NEW_ENDS;
        let mut out = Vec::new();
        for (path, &(size, mtime)) in &look.found {
            // (One at an archived item's place may be a new file.)
            if self
                .by_path(path)
                .is_some_and(|e| e.archived.is_none() || e.kind == crate::recording::KIND)
            {
                continue;
            }
            let recording = look.recordings.contains(path);
            if !gone.contains(&(size, mtime, recording)) {
                if room == 0 {
                    continue;
                }
                room -= 1;
            }
            if let Some(file) = self.full(path) {
                out.push(EndsOf {
                    path: path.clone(),
                    file,
                    recording,
                    at: (size, mtime),
                });
            }
        }
        out
    }

    /// The items with no SHA-256 whose files' ends are not read yet, by id
    /// ([`Index::set_ends`]). Recordings too.
    pub(crate) fn without_ends(&self) -> impl Iterator<Item = (&str, EndsOf)> {
        self.items
            .values()
            .filter(|e| e.sha256.is_none() && e.ends.is_none() && e.archived.is_none())
            .filter(|e| !self.growing.contains(&e.path))
            .filter_map(|e| {
                let of = EndsOf {
                    path: e.path.clone(),
                    file: self.full(&e.path)?,
                    recording: e.kind == crate::recording::KIND,
                    at: (e.size, e.mtime),
                };
                Some((e.id.as_str(), of))
            })
    }

    /// Item `id`'s file's ends ([`Entry::ends`]), read at its size and time `at`: not taken
    /// if it changed since, or has its SHA-256 by now. (Not told: nothing people see.)
    pub(crate) fn set_ends(&mut self, id: &str, at: (u64, u64), ends: String) {
        if let Some(e) = self.items.get_mut(id)
            && (e.size, e.mtime) == at
            && e.sha256.is_none()
        {
            e.ends = Some(ends);
        }
    }

    /// Items whose SHA-256 is to be worked out: (id, path): those without one, and those
    /// whose SHA-256 is to be checked after a move ([`Entry::unsettled`]). Not recordings:
    /// a folder has none. In the order to do them: new files first, so that one that is
    /// an item kept aside is it again soon; the checks last, but those of a new file's size
    /// before it (one that fails gives an item back that the new file may be).
    pub fn unhashed(&self) -> Vec<(String, String)> {
        let left: Vec<&Entry> = self.items.values().filter(|e| e.to_hash()).collect();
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

    /// The first of [`unhashed`](Self::unhashed) that `may` be done now, without the list
    /// (asked for before each file: a new library has thousands).
    pub(crate) fn next_unhashed(&self, may: impl Fn(&Entry) -> bool) -> Option<&Entry> {
        let left = || self.items.values().filter(|e| e.to_hash());
        // The first new file, the first other one without a SHA-256, the first check.
        let mut first: [Option<&Entry>; 3] = [None; 3];
        let mut any_new = false;
        for e in left() {
            let turn = match (e.sha256.is_some(), e.unsettled) {
                (false, true) => 0,
                (false, false) => 1,
                (true, _) => 2,
            };
            any_new |= turn == 0;
            if first[turn].is_none() && may(e) {
                first[turn] = Some(e);
            }
        }
        // (A check of a new file's size goes before it.)
        if any_new && first[2].is_some() {
            let new: HashSet<u64> = left()
                .filter(|e| e.unsettled && e.sha256.is_none())
                .map(|e| e.size)
                .collect();
            let before = left().find(|e| e.sha256.is_some() && new.contains(&e.size) && may(e));
            if before.is_some() {
                return before;
            }
        }
        first.into_iter().flatten().next()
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
    /// a new one. (Never taken for that item edited in place: its SHA-256 was not read from
    /// this file, [`Entry::sha_here`].)
    ///
    /// An item with a copy in the bucket whose file has only another time ([`Entry::copy_waits`])
    /// keeps the copy as it is when its SHA-256 is the same; with another it was edited in
    /// place: it keeps its id, and the copy is kept as a version.
    pub fn set_sha(&mut self, id: &str, at: (u64, u64), sha: String) {
        let Some(e) = self.items.get(id) else {
            return;
        };
        if (e.size, e.mtime) != at || (e.sha256.is_some() && !e.unsettled) {
            return;
        }
        if e.sha256.as_deref() == Some(sha.as_str()) {
            // (Moved, as it was taken to be; or given another time only.)
            if let Some(e) = self.items.get_mut(id) {
                (e.unsettled, e.sha_here) = (false, true);
                e.copy_at_its_time();
            }
            return;
        }
        if e.copy_waits() {
            let Some(mut e) = self.take(id) else {
                return;
            };
            (e.sha256, e.ends) = (Some(sha), None);
            (e.unsettled, e.sha_here) = (false, true);
            self.put(e);
            self.note("changed", id);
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
            (old.sha256, old.unsettled, old.ends) = (Some(sha), false, None);
            old.sha_here = true;
            old.copy_at_its_time();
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
            (e.sha256, e.unsettled, e.ends) = (Some(sha), false, None);
            e.sha_here = true;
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
        (e.sha256, e.unsettled, e.ends) = (Some(sha.to_owned()), false, None);
        e.sha_here = true;
        e.copy_at_its_time();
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

    /// The file of `x` was read by a check of the library and has the SHA-256 its item has:
    /// kept with the item ([`Entry::sha_here`]), if both are as they were. Whether anything
    /// changed. (Not told.)
    pub(crate) fn sha_found_here(&mut self, x: &Checked) -> bool {
        let Some(e) = self.items.get_mut(&x.id) else {
            return false;
        };
        if !x.is_still(e) || e.path != x.path || (e.sha_here && !e.unsettled) {
            return false;
        }
        (e.unsettled, e.sha_here) = (false, true);
        e.copy_at_its_time();
        true
    }

    /// Items whose file has another SHA-256 put right, all at once: `wrong`, each with
    /// its file's own. All are taken out first. One whose file was edited in place
    /// ([`edited_in_place`](Self::edited_in_place)) keeps its id and all it has, with the
    /// new SHA-256. Each other file is the item its bytes are, of those taken out or kept aside (its id, title, tags, programs' data and
    /// sets with it), else a new one. An item no file is found for stays kept aside. Holders'
    /// marks and sets go on naming the item, wherever its file is. One that changed since
    /// its file was read is passed over.
    pub(crate) fn put_right(&mut self, wrong: &[Checked]) -> Righted {
        let mut r = Righted::default();
        let now = idn_common::epoch::secs();
        let mut out: Vec<(Entry, &Checked)> = Vec::new();
        for x in wrong {
            let still = self.items.get(&x.id).is_some_and(|e| {
                x.is_still(e)
                    && (e.path == x.path || !e.unsettled)
                    && self
                        .full(&e.path)
                        .and_then(|f| self.seen(&f).ok()?)
                        .is_some_and(|m| (m.len(), mtime_of(&m)) == x.at)
            });
            let Some(e) = still.then(|| self.take(&x.id)).flatten() else {
                r.skipped += 1;
                continue;
            };
            out.push((e, x));
        }
        // (Told of all of them before any is put back.)
        let edited = self.edited_in_place(&out, wrong);
        let mut files = Vec::new();
        let mut taken: BTreeSet<&str> = BTreeSet::new();
        for (mut e, x) in out {
            if edited.contains(x.id.as_str()) {
                (e.sha256, e.ends) = (Some(x.sha.clone()), None);
                (e.unsettled, e.sha_here) = (false, true);
                if e.kind == "font" {
                    e.font = self.full(&e.path).and_then(|f| self.font_at(&e.kind, &f));
                }
                self.put(e);
                self.note("changed", &x.id);
                r.edited += 1;
                r.given.push(x.id.clone());
                continue;
            }
            files.push((e.path.clone(), x));
            taken.insert(x.id.as_str());
            // (Its path is another file's: it comes back by its bytes only.)
            (e.unsettled, e.sha_here) = (true, false);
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

    /// The ids of those of `out` (items taken out of the index, each with its file as a
    /// check read it) whose file was rewritten where it is, its size and time kept (a tag
    /// editor). Only when nothing else explains the other bytes: the item's SHA-256 was read
    /// from the file at this path ([`Entry::sha_here`]); no item, here, kept aside or of
    /// `wrong` (all the check found), has the file's new SHA-256; none has the old one, nor
    /// does any file of `wrong`; and no file of that size is still to be read, which could
    /// be the item's own, renamed. One whose file has another time than its copy in the bucket
    /// was edited there as well ([`Entry::copy_waits`]).
    fn edited_in_place(&self, out: &[(Entry, &Checked)], wrong: &[Checked]) -> HashSet<String> {
        if !out.iter().any(|(e, _)| e.sha_here || e.copy_waits()) {
            return HashSet::new();
        }
        let had: HashSet<&str> = wrong.iter().map(|x| x.was.as_str()).collect();
        let read: HashSet<&str> = wrong.iter().map(|x| x.sha.as_str()).collect();
        let to_read: HashSet<u64> = self
            .items
            .values()
            .filter(|e| {
                (e.sha256.is_none() || e.unsettled)
                    && e.kind != crate::recording::KIND
                    && e.archived.is_none()
            })
            .map(|e| e.size)
            .collect();
        out.iter()
            .filter(|(e, x)| {
                e.copy_waits()
                    || (e.sha_here
                        && !had.contains(x.sha.as_str())
                        && !read.contains(x.was.as_str())
                        && !to_read.contains(&e.size)
                        && !self.shas.contains_key(&x.sha)
                        && !self.shas.contains_key(&x.was)
                        && self.gone_with(&x.sha, &e.path).is_none())
            })
            .map(|(e, _)| e.id.clone())
            .collect()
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
        let at = full.clone();
        let m = self.reached(&[&full], move || std::fs::metadata(at))?;
        let mut e = Entry {
            sha256: Some(sha),
            sha_here: true,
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
        let id = &self.resolve(id).to_owned();
        let Some((e, into, folder, name)) = self.may_move(id, folder, confirm)? else {
            return self.items.get(id).cloned().ok_or("no such item".into());
        };
        // An archived item: its place in the library changes, its object stays where it
        // is in the bucket (its key kept with it). An archived recording's folder (its
        // small files) moves as any recording's, below.
        let folder_here =
            e.kind == crate::recording::KIND && self.full(&e.path).is_some_and(|d| d.is_dir());
        if e.archived.is_some() && !folder_here {
            let path = self
                .free_path(&folder, &into, &name)
                .map_err(|x| x.to_string())?;
            let Some(mut e) = self.take(id) else {
                return Err("no such item".into());
            };
            e.path = path;
            self.put(e.clone());
            self.note("changed", id);
            return Ok(e);
        }
        self.make_folder(&into).map_err(|x| x.to_string())?;
        let to = self
            .free_place_in(&into, &name)
            .map_err(|x| x.to_string())?;
        let from = self.full(&e.path).ok_or("no such folder")?;
        self.move_file(&from, &to).map_err(|x| x.to_string())?;
        let path = in_folder(&folder, &to);
        let Some(mut e) = self.take(id) else {
            return Err("no such item".into());
        };
        e.path = path;
        self.put(e.clone());
        self.note("changed", id);
        Ok(e)
    }

    /// Whether item `id` may be moved into `folder` now ([`move_to`](Self::move_to)): the
    /// item, the folder on disk and in the library, and its file's name. `None`: it is there
    /// already.
    #[allow(clippy::type_complexity)]
    pub(crate) fn may_move(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
    ) -> Result<Option<(Entry, PathBuf, String, String)>, String> {
        let (into, folder) = self.folder_place(folder)?;
        let id = self.resolve(id);
        let e = self.items.get(id).cloned().ok_or("no such item")?;
        if !self.may_write(&e.path) {
            return Err(READ_ONLY_SHARE.to_owned() + ": move it there");
        }
        self.not_growing(&e)?;
        if e.kind == crate::recording::KIND && folder != crate::recording::FOLDER {
            return Err(format!(
                "a recording stays in {}/ (elsewhere it would be a folder of files)",
                crate::recording::FOLDER
            ));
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
            return Ok(None);
        }
        Ok(Some((e, into, folder, name)))
    }

    /// A library path in folder `folder` (its place on disk `into`) for a file named
    /// `name`: itself, else "NAME (2).EXT"…, free on disk and among the items (an archived
    /// item's place has no file). An error: its indexed folder doesn't answer, and none is
    /// known to be free.
    pub(crate) fn free_path(&self, folder: &str, into: &Path, name: &str) -> io::Result<String> {
        let mut failed = None;
        let free = idn_common::fsutil::free_name(name, |f| {
            let disk = into.join(f);
            if self.paths.contains_key(&in_folder(folder, &disk)) {
                return true;
            }
            match self.seen(&disk) {
                Ok(there) => there.is_some(),
                Err(e) => {
                    // (Ends the search: the name isn't used.)
                    failed = Some(e);
                    false
                }
            }
        });
        match failed {
            Some(e) => Err(e),
            None => Ok(in_folder(folder, &into.join(free))),
        }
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
        let there = self.can_be_marked();
        let known: Vec<String> = ids
            .iter()
            .map(|id| self.resolve(id))
            .filter(|id| there(id))
            .map(str::to_owned)
            .collect();
        drop(there);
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
        let had = self.marks.get(holder).cloned().unwrap_or_default();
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
        let new: Vec<String> = set.difference(&had).cloned().collect();
        if n == 0 {
            self.marks.remove(holder);
        }
        for id in new {
            self.owe(&id);
        }
        Ok(n)
    }

    /// Whether an id (an item's own, not an alias) may be marked: of an item here, in the
    /// trash or kept aside.
    fn can_be_marked(&self) -> impl Fn(&str) -> bool + '_ {
        let aside: HashSet<&str> = self.gone.iter().map(|(e, ..)| e.id.as_str()).collect();
        move |id| self.items.contains_key(id) || self.trash.contains_key(id) || aside.contains(id)
    }

    /// The ones of `ids` that [`mark`](Self::mark) passes over: no item has them. (With
    /// `how` `remove`, not one `holder` has a mark on: that mark goes.)
    pub fn unknown_marks(&self, holder: &str, how: &str, ids: &[String]) -> Vec<String> {
        let there = self.can_be_marked();
        let held = self.marks.get(holder).filter(|_| how == "remove");
        ids.iter()
            .filter(|id| !there(self.resolve(id)) && !held.is_some_and(|h| h.contains(*id)))
            .cloned()
            .collect()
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

/// A recording only in the bucket whose sound files seem to be back in its folder
/// ([`Index::sound_there`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SoundBack {
    pub(crate) id: String,
    /// Its objects' ([`Archived::key`]).
    pub(crate) key: String,
    pub(crate) dir: PathBuf,
    /// Its files as they are kept in the bucket, each with the time the one here has.
    pub(crate) files: Vec<ArchivedFile>,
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
    /// Files edited in place: their items kept, with the new SHA-256.
    pub(crate) edited: u64,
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

/// Whether the file at `path` is surely not that of `e`, an item with no SHA-256: their ends
/// differ ([`Entry::ends`]; `ends`: those of the files found, by path). Not known where
/// either's weren't read.
fn another_file(e: &Entry, path: &str, ends: &HashMap<String, String>) -> bool {
    e.sha256.is_none()
        && e.ends
            .as_ref()
            .is_some_and(|was| ends.get(path).is_some_and(|now| now != was))
}

/// How much of a file is read at its beginning and at its end ([`Entry::ends`]).
pub(crate) const END_BYTES: u64 = 64 * 1024;

/// How many new files' ends a look reads itself ([`Index::ends_to_read`]): a few files
/// copied in are known by them at once, and a large library doesn't hold up the look.
const NEW_ENDS: usize = 32;

/// A file whose ends are to be read ([`Entry::ends`]).
#[derive(Debug)]
pub(crate) struct EndsOf {
    /// Its library path.
    pub(crate) path: String,
    /// The file, or the recording's folder.
    file: PathBuf,
    recording: bool,
    /// Its size and time (a recording's folder's), as found.
    pub(crate) at: (u64, u64),
}

impl EndsOf {
    /// The SHA-256 of its first and last [`END_BYTES`] (a recording's: of its manifest's);
    /// `None` when it can't be read, or isn't as it was found.
    pub(crate) fn read(&self) -> Option<String> {
        use std::io::{Read as _, Seek as _};
        let manifest = self.file.join(crate::recording::SESSION);
        let file = if self.recording {
            &manifest
        } else {
            &self.file
        };
        let mut f = std::fs::File::open(file).ok()?;
        let len = f.metadata().ok()?.len();
        let mut bytes = Vec::new();
        (&mut f).take(END_BYTES).read_to_end(&mut bytes).ok()?;
        if len > END_BYTES {
            let from = END_BYTES.max(len - END_BYTES);
            f.seek(io::SeekFrom::Start(from)).ok()?;
            (&mut f).take(END_BYTES).read_to_end(&mut bytes).ok()?;
        }
        // (Looked at after the read: one still being written is read again later.)
        let now = if self.recording {
            crate::recording::stat(&self.file).ok()?
        } else {
            let m = f.metadata().ok()?;
            (m.len(), mtime_of(&m))
        };
        (now == self.at).then(|| idn_open_protocol::hash::sha256_hex(&bytes))
    }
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
    /// The ends of files among `found`, those read ([`Look::read_ends`]).
    pub(super) ends: HashMap<String, String>,
    /// The files at an archived item's place read to have other bytes than the item's, each
    /// with its size and time then ([`Look::another_at`]).
    pub(super) others: HashMap<String, (u64, u64)>,
    /// The files among `found` still being written by their recorder
    /// ([`crate::recording::path_growing`]).
    pub(super) growing: BTreeSet<String>,
    /// The mounts of the indexed folders whose own wasn't known yet ([`Root::mount`]).
    pub(super) mounts: BTreeMap<String, PathBuf>,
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

    /// The file at `path`, an archived item's place, has other bytes than that item: read
    /// at its size and time `at` ([`Index::at_archived_places`]).
    pub(crate) fn another_at(&mut self, path: String, at: (u64, u64)) {
        self.others.insert(path, at);
    }

    /// The ends of `files` read ([`Index::ends_to_read`]), for the look to be taken in with:
    /// those in one of the indexed folders `roots` for as long as it answers.
    pub(crate) fn read_ends(&mut self, files: Vec<EndsOf>, roots: &BTreeMap<String, Root>) {
        let mut on_shares: BTreeMap<String, Vec<EndsOf>> = BTreeMap::new();
        for f in files {
            let share = f.path.strip_prefix('@').and_then(|p| p.split_once('/'));
            if let Some((n, _)) = share {
                on_shares.entry(n.to_owned()).or_default().push(f);
            } else if let Some(ends) = f.read() {
                self.ends.insert(f.path, ends);
            }
        }
        for (name, files) in on_shares {
            let Some(root) = roots.get(&name) else {
                continue;
            };
            let read = reach::within(&root.path, move |steps| {
                files
                    .into_iter()
                    .take_while(|_| steps.one())
                    .filter_map(|f| {
                        let ends = f.read()?;
                        Some((f.path, ends))
                    })
                    .collect::<Vec<_>>()
            });
            self.ends.extend(read.into_iter().flatten());
        }
    }
}

/// Looks at the library's folder `dir` and its indexed folders `roots` (no index held:
/// a big folder or a slow share takes a while). None when the library's own folder is out
/// of reach (a drive not mounted yet): nothing changed then, not every item gone (their
/// ids and marks would be lost).
pub fn look(dir: &Path, roots: &BTreeMap<String, Root>) -> Option<Look> {
    look_until(dir, roots, &BTreeSet::new(), &Arc::default())
}

/// [`look`], given up (`None`) once `stop` is set: half a look says nothing. The indexed
/// folders `out` are taken as out of reach, not looked at ([`Index::outs`]); so is one that
/// stops answering while it is looked at ([`reach::within`]).
pub(crate) fn look_until(
    dir: &Path,
    roots: &BTreeMap<String, Root>,
    out: &BTreeSet<String>,
    stop: &Arc<AtomicBool>,
) -> Option<Look> {
    if !dir.is_dir() {
        return None;
    }
    let mut l = Look::default();
    let own = Walk {
        root: dir,
        prefix: "",
        all_files: crate::filekinds::OWN_FOLDER_ALL_FILES,
        stop,
        steps: &reach::Steps::default(),
    };
    walk(
        &own,
        dir,
        &mut l.found,
        Some((&mut l.folders, &mut l.recordings)),
        &mut l.unreachable,
    );
    l.growing = crate::recording::growing_files(dir, l.found.keys());
    for (name, root) in roots {
        let looked = if out.contains(name) {
            None
        } else {
            let (prefix, share, stop) = (format!("@{name}/"), root.clone(), stop.clone());
            reach::within(&root.path, move |steps| {
                look_share(&prefix, &share, &stop, steps)
            })
        };
        let Some(looked) = looked.flatten() else {
            l.unreachable.push(format!("@{name}/"));
            continue;
        };
        if let Some(m) = looked.mount {
            l.mounts.insert(name.clone(), m);
        }
        l.unreachable.extend(looked.unreachable);
        l.found.extend(looked.found);
    }
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    l.folders.sort();
    Some(l)
}

/// What a look at one indexed folder found ([`look_share`]), as [`Look`] has it.
struct ShareLook {
    found: BTreeMap<String, (u64, u64)>,
    unreachable: Vec<String>,
    /// Its mount, when it wasn't known yet.
    mount: Option<PathBuf>,
}

/// Looks at the indexed folder `share`, its paths told after `prefix`. `None`: it isn't there.
/// (One with nothing in it at all is taken for a share not mounted, an empty mount point,
/// rather than for every file deleted: its items are kept as they were. So is one that is no
/// longer on its mount, whatever is in the folder under it.)
fn look_share(
    prefix: &str,
    share: &Root,
    stop: &AtomicBool,
    steps: &reach::Steps,
) -> Option<ShareLook> {
    if !share.there() {
        return None;
    }
    let mount = match share.mount {
        None => reach::mount_of(&share.path),
        Some(_) => None,
    };
    let (mut here, mut unreachable) = (BTreeMap::new(), Vec::new());
    let of = Walk {
        root: &share.path,
        prefix,
        all_files: share.all_files,
        stop,
        steps,
    };
    walk(&of, &share.path, &mut here, None, &mut unreachable);
    // (Unmounted while it was walked: what was found says nothing.)
    if !share.there() {
        return None;
    }
    let found = here.into_iter().map(|(p, v)| (format!("{prefix}{p}"), v));
    Some(ShareLook {
        found: found.collect(),
        unreachable,
        mount,
    })
}

/// What [`walk`] goes through: the folder `root` (its paths told after `prefix`), whether
/// every file is taken, what gives the walk up part way, and the entries it read.
struct Walk<'a> {
    root: &'a Path,
    prefix: &'a str,
    all_files: bool,
    stop: &'a AtomicBool,
    steps: &'a reach::Steps,
}

/// The library's files under `at` (shown names only; not the metadata folder; media only
/// unless `all_files`, [`crate::filekinds::taken`]): path → (size, time); its folders
/// and its recordings into `own` when given (the library's own folder: a recording, a
/// folder in `Recordings/` with a `session.json`, is one entry with its folder's bytes
/// and newest time, nothing in it looked at). (Links are not followed.)
/// What can't be read now goes into `unreachable`, each path after `prefix` ([`Look`]):
/// a folder that failed to list was taken as empty, and every item in it removed with
/// its id, for a share's error of a moment.
fn walk(
    of: &Walk<'_>,
    at: &Path,
    out: &mut BTreeMap<String, (u64, u64)>,
    mut own: Option<(&mut Vec<String>, &mut BTreeSet<String>)>,
    unreachable: &mut Vec<String>,
) {
    let (root, prefix, all_files) = (of.root, of.prefix, of.all_files);
    let this = match rel(root, at) {
        Some(p) => format!("{prefix}{p}/"),
        None => prefix.to_owned(),
    };
    let Ok(rd) = std::fs::read_dir(at) else {
        unreachable.push(this);
        return;
    };
    for e in rd {
        if !of.steps.one() || of.stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(e) = e else {
            // (Which entry is unknown: the whole folder kept.)
            unreachable.push(this.clone());
            continue;
        };
        let name = e.file_name().to_string_lossy().into_owned();
        if crate::merge::left_copy(&name) {
            let _ = std::fs::remove_file(e.path()).or_else(|_| std::fs::remove_dir_all(e.path()));
        }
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
            let own = own.as_mut().map(|(f, r)| (&mut **f, &mut **r));
            walk(of, &e.path(), out, own, unreachable);
        } else if m.is_file()
            && crate::filekinds::taken(&name, all_files)
            && let Some(p) = rel(root, &e.path())
        {
            out.insert(p, (m.len(), mtime_of(&m)));
        }
    }
}

impl Entry {
    /// Whether its SHA-256 is to be worked out, or checked after a move
    /// ([`Index::unhashed`]).
    pub(crate) fn to_hash(&self) -> bool {
        (self.sha256.is_none() || self.unsettled)
            && self.kind != crate::recording::KIND
            && self.archived.is_none()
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
pub fn sha256_paced(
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
        reach::tick();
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
