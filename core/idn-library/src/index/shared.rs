//! Indexed folders whose index is kept on the folder itself (a root's `shared_index`
//! switch, idn-extensions.md §E.12.11.3): several servers indexing one share see the same
//! items with the same ids, the same trash, aliases and holders' marks.
//!
//! The share's part of the index is written in the share's own `.library/` folder, in the
//! library's own form ([`super::journal`]), paths there relative to the share (each server
//! may name the share differently). The rest stays in the library's own files.
//!
//! Writing: under a lock file on the share ([`Lock`]: made only if missing; one older than
//! [`LOCK_STALE`] by the share's own clock is taken over), and only when nothing was
//! written there since this server last read it; else the write waits for the next
//! [`Index::follow_shares`], which reads what the others wrote first.
//!
//! Following ([`Index::follow_shares`], every few seconds): a share whose files changed
//! since is read again; what others changed is taken in (and told on the feed), except
//! what this server changed itself and hasn't written yet (that is written after: the last
//! writer wins). Two servers that took in the same new file each gave it an id: the one
//! already on the share stays, the other answers as it (an alias).
//!
//! Turned on where the share already has an index (another server's): this server's ids
//! for the same files become aliases of the share's, so what programs kept still answers.

use super::journal::{self, Written};
use super::{Index, META_DIR, Replaced, Trashed};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// How long a write waits for another server's lock on the share.
pub const LOCK_WAIT: Duration = Duration::from_secs(5);
/// A lock older than this (by the share's clock) was left by a server that stopped.
pub const LOCK_STALE: Duration = Duration::from_secs(30);
/// A lock held is written again this often (its time by the share's clock), so a long
/// write isn't taken for one left by a server that stopped.
const LOCK_REFRESH: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(10)
};
/// The lock file in the share's [`META_DIR`].
const LOCK_FILE: &str = "index.lock";

/// What this server knows of a share's index files.
#[derive(Debug, Default)]
pub(crate) struct ShareState {
    /// The share's part as its files hold it (as last read or written).
    written: Written,
    /// Their sizes and times then; `None`: not read yet.
    seen: Option<Stamp>,
}

/// The index files' sizes and modification times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Stamp([u128; 4]);

fn stamp(share: &Path) -> Stamp {
    let meta = share.join(META_DIR);
    let of = |p: PathBuf| {
        std::fs::metadata(p).map_or((0, 0), |m| {
            let t = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            (m.len() as u128, t)
        })
    };
    let (a, b) = of(meta.join(super::INDEX_FILE));
    let (c, d) = of(meta.join(journal::JOURNAL_FILE));
    Stamp([a, b, c, d])
}

/// A lock on a share's index files, let go of when dropped; kept fresh while held
/// ([`LOCK_REFRESH`]).
pub(crate) struct Lock {
    path: PathBuf,
    mine: String,
    /// Dropped to stop the refreshing thread, which is then waited for.
    refresh: Option<(std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>)>,
}

/// Writes `mine` again into the lock at `path` every [`LOCK_REFRESH`] while it is still
/// this one's, until `stop` is dropped.
fn keep_fresh(path: PathBuf, mine: String, stop: std::sync::mpsc::Receiver<()>) {
    use std::sync::mpsc::RecvTimeoutError;
    while let Err(RecvTimeoutError::Timeout) = stop.recv_timeout(LOCK_REFRESH) {
        if std::fs::read_to_string(&path).ok().as_deref() != Some(mine.as_str()) {
            return;
        }
        // (The same bytes written over: the share sets the time by its own clock.)
        let wrote = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|mut f| f.write_all(mine.as_bytes()));
        if let Err(e) = wrote {
            idn_open_protocol::log::log(&format!(
                "library: {}: not kept fresh: {e}",
                path.display()
            ));
        }
    }
}

impl Lock {
    /// The lock on the index files in `share`, waiting up to [`LOCK_WAIT`] for another's.
    pub(crate) fn take(share: &Path) -> io::Result<Lock> {
        let meta = share.join(META_DIR);
        std::fs::create_dir_all(&meta)?;
        let path = meta.join(LOCK_FILE);
        let mine = format!(
            "{} {} {}",
            std::process::id(),
            super::new_id(),
            idn_common::epoch::secs()
        );
        let end = Instant::now() + LOCK_WAIT;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    f.write_all(mine.as_bytes())?;
                    let (tx, rx) = std::sync::mpsc::channel();
                    let (p, m) = (path.clone(), mine.clone());
                    let refresh = std::thread::Builder::new()
                        .name("idn-library-lock".into())
                        .spawn(move || keep_fresh(p, m, rx))
                        .ok()
                        .map(|h| (tx, h));
                    return Ok(Lock {
                        path,
                        mine,
                        refresh,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    // (Removed only if it is still the stale one looked at: another server
                    // may have taken it over and made its own meanwhile.)
                    let held = std::fs::read_to_string(&path).ok();
                    if stale(&meta, &path)
                        && held.is_some()
                        && std::fs::read_to_string(&path).ok() == held
                    {
                        idn_open_protocol::log::log(&format!(
                            "library: {}: taken over (left by a server that stopped)",
                            path.display()
                        ));
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                }
                Err(e) => return Err(e),
            }
            if Instant::now() >= end {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{}: another server is writing the index", path.display()),
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.refresh.take() {
            drop(stop);
            let _ = thread.join();
        }
        // (Only if still this one's: one taken over as stale isn't removed from its new
        // holder.)
        if std::fs::read_to_string(&self.path).is_ok_and(|s| s == self.mine) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Whether the lock at `lock` is older than [`LOCK_STALE`] by the share's own clock (a
/// file written there now: servers' clocks differ).
fn stale(meta: &Path, lock: &Path) -> bool {
    let Ok(locked) = std::fs::metadata(lock).and_then(|m| m.modified()) else {
        return false;
    };
    let probe = meta.join(format!(".clock-{}-{}", std::process::id(), super::new_id()));
    let now = std::fs::write(&probe, b"")
        .and_then(|()| std::fs::metadata(&probe))
        .and_then(|m| m.modified());
    let _ = std::fs::remove_file(&probe);
    now.ok()
        .and_then(|n| n.duration_since(locked).ok())
        .is_some_and(|age| age > LOCK_STALE)
}

/// A share's damaged index files moved aside (`….damaged-SECS`), under the share's lock,
/// so a whole one can be written in their place.
fn set_aside(share: &Path) -> io::Result<()> {
    let _lock = Lock::take(share)?;
    let meta = share.join(META_DIR);
    let at = idn_common::epoch::secs();
    for f in [super::INDEX_FILE, journal::JOURNAL_FILE] {
        let from = meta.join(f);
        if from.is_file() {
            std::fs::rename(&from, meta.join(format!("{f}.damaged-{at}")))?;
        }
    }
    Ok(())
}

/// `path` (`@NAME/…`) relative to share `name`, if it is in it.
fn inside<'a>(name: &str, path: &'a str) -> Option<&'a str> {
    path.strip_prefix('@')?
        .strip_prefix(name)?
        .strip_prefix('/')
}

impl Index {
    /// The indexed folders whose index is kept on themselves.
    pub(crate) fn shared_roots(&self) -> Vec<String> {
        self.roots
            .iter()
            .filter(|(_, r)| r.shared_index)
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// The share whose index keeps the thing at library path `path`, if any.
    pub(crate) fn share_of_path(&self, path: &str) -> Option<String> {
        let (n, _) = path.strip_prefix('@')?.split_once('/')?;
        self.roots
            .get(n)
            .filter(|r| r.shared_index)
            .map(|_| n.to_owned())
    }

    /// The share whose index keeps item `id` (here or in the trash), if any.
    fn share_of_item(&self, id: &str) -> Option<String> {
        let path = match self.items.get(id) {
            Some(e) => &e.path,
            None => &self.trash.get(id)?.entry.path,
        };
        self.share_of_path(path)
    }

    /// Whether the thing at `path` belongs to `part` (`None`: the library's own files).
    fn in_part(&self, part: Option<&str>, share: Option<String>) -> bool {
        share.as_deref() == part
    }

    /// The part of the index kept in `part`'s files (`None`: the library's own), as an
    /// index of its own. A share's part: its items, trash, aliases to its items, holders'
    /// marks on them and versions of them, paths relative to the share; the library's
    /// part: everything else, with its settings and the items kept aside. (Not the sets,
    /// which are all the library's: written from this index's own, not copied.)
    pub(crate) fn part(&self, part: Option<&str>) -> Index {
        let rel = |path: &str| match part {
            Some(n) => inside(n, path).unwrap_or(path).to_owned(),
            None => path.to_owned(),
        };
        let mut p = Index {
            dir: match part {
                Some(n) => self
                    .roots
                    .get(n)
                    .map_or_else(PathBuf::new, |r| r.path.clone()),
                None => self.dir.clone(),
            },
            ..Default::default()
        };
        for e in self.items.values() {
            if self.in_part(part, self.share_of_path(&e.path)) {
                let mut e = e.clone();
                e.path = rel(&e.path);
                p.items.insert(e.id.clone(), e);
            }
        }
        for t in self.trash.values() {
            if self.in_part(part, self.share_of_path(&t.entry.path)) {
                let mut t = t.clone();
                t.entry.path = rel(&t.entry.path);
                p.trash.insert(t.entry.id.clone(), t);
            }
        }
        for r in self.replaced.values() {
            let share = (r.what == "item")
                .then(|| self.share_of_item(&r.of))
                .flatten();
            if self.in_part(part, share) {
                let mut r = r.clone();
                if let Some(path) = r.was["path"].as_str().map(rel) {
                    r.was["path"] = json!(path);
                }
                p.replaced.insert(r.id.clone(), r);
            }
        }
        for (from, to) in &self.aliases {
            if self.in_part(part, self.share_of_item(self.resolve(to))) {
                p.aliases.insert(from.clone(), to.clone());
            }
        }
        for (h, ids) in &self.marks {
            let mine: BTreeSet<String> = ids
                .iter()
                .filter(|id| self.in_part(part, self.share_of_item(id)))
                .cloned()
                .collect();
            // (A holder with no marks in a share isn't written there.)
            if !mine.is_empty() || (part.is_none() && ids.is_empty()) {
                p.marks.insert(h.clone(), mine);
            }
        }
        if part.is_none() {
            p.seq = self.seq;
            p.trash_days = self.trash_days;
            p.previews = self.previews;
            p.roots = self.roots.clone();
            p.top_sets = self.top_sets.clone();
            p.gone = self.gone.clone();
            p.unneeded = self.unneeded.clone();
        }
        p
    }

    /// Writes share `name`'s part to its files, under its lock, if nothing was written
    /// there since this server last read them (else after the next follow). `whole`: the
    /// whole snapshot.
    pub(crate) fn write_share(&self, name: &str, whole: bool) -> io::Result<()> {
        let Some(root) = self.roots.get(name).filter(|r| r.shared_index) else {
            return Ok(());
        };
        let mut shares = self.shares.borrow_mut();
        let st = shares.entry(name.to_owned()).or_default();
        // (No index files there and nothing else either: a share not mounted, an empty
        // mount point; nothing is written onto the disk under it. Written once it's back.)
        if stamp(&root.path) == Stamp::default() && super::empty_dir(&root.path) {
            return Ok(());
        }
        let _lock = Lock::take(&root.path)?;
        let now = stamp(&root.path);
        let behind = match st.seen {
            Some(seen) => seen != now,
            None => now != Stamp::default(),
        };
        if behind {
            return Ok(());
        }
        let part = self.part(Some(name));
        *part.written.borrow_mut() = std::mem::take(&mut st.written);
        let wrote = journal::save(&part, &part.sets, whole);
        st.written = part.written.into_inner();
        st.seen = Some(stamp(&root.path));
        wrote
    }

    /// Reads again the shares whose index files others changed, takes in what they
    /// changed (told on the feed), and writes what this server changed since. Whether
    /// anything was taken in.
    pub fn follow_shares(&mut self) -> bool {
        let names = self.shared_roots();
        self.shares
            .borrow_mut()
            .retain(|n, _| names.iter().any(|x| x == n));
        let mut changed = false;
        for n in names {
            changed |= self.follow_share(&n);
            if let Err(e) = self.write_share(&n, false) {
                idn_open_protocol::log::log(&format!("library: share {n}: not written: {e}"));
            }
        }
        changed
    }

    /// The shares whose index is kept on them read (at load).
    pub(super) fn follow_all(&mut self) {
        for n in self.shared_roots() {
            self.follow_share(&n);
        }
    }

    /// Share `name`'s files read again if they changed: what others changed taken in.
    pub(super) fn follow_share(&mut self, name: &str) -> bool {
        let Some(root) = self.roots.get(name).cloned() else {
            return false;
        };
        let now = stamp(&root.path);
        {
            let mut shares = self.shares.borrow_mut();
            let st = shares.entry(name.to_owned()).or_default();
            if st.seen == Some(now) {
                return false;
            }
            if now == Stamp::default() {
                // (Nothing there yet: this server's write makes it.)
                st.seen = Some(now);
                return false;
            }
        }
        let theirs = match Index::load(&root.path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                // (Damaged: set aside, and this server's part written whole in its place,
                // so the share's ids go on rather than staying unread for good.)
                idn_open_protocol::log::log(&format!("library: share {name}: {e}"));
                if let Err(e) = set_aside(&root.path) {
                    idn_open_protocol::log::log(&format!(
                        "library: share {name}: its damaged index not set aside: {e}"
                    ));
                    return false;
                }
                let mut shares = self.shares.borrow_mut();
                let st = shares.get_mut(name).unwrap();
                st.written = Written::default();
                st.seen = Some(stamp(&root.path));
                return false;
            }
            Err(e) => {
                idn_open_protocol::log::log(&format!("library: share {name}: not read: {e}"));
                return false;
            }
        };
        // (Read while another server folded its journal into its snapshot: the two may not
        // belong together. Read again at the next look.)
        if stamp(&root.path) != now {
            return false;
        }
        let was = std::mem::take(&mut self.shares.borrow_mut().get_mut(name).unwrap().written);
        // (Never read nor written: a write that failed leaves what was there before, unknown
        // only in that the next write is whole, and isn't a first read.)
        let first = !was.is_known() && was.items().is_empty() && was.trash().is_empty();
        let mine = self.part(Some(name));
        let changed = self.take_in(name, &theirs, &was, &mine, first);
        let mut shares = self.shares.borrow_mut();
        let st = shares.get_mut(name).unwrap();
        st.written = Written::as_read(&theirs);
        st.seen = Some(now);
        changed
    }

    /// What `theirs` (share `name`'s files now) changed since `was` (as last read),
    /// taken in where this server hasn't changed it itself (`mine`: its part now). `first`:
    /// the share read for the first time since this server turned it on or started.
    fn take_in(
        &mut self,
        name: &str,
        theirs: &Index,
        was: &Written,
        mine: &Index,
        first: bool,
    ) -> bool {
        let abs = |path: &str| format!("@{name}/{path}");
        let mut changed = false;
        if first {
            // This server's own ids for files the share already has: aliases of the
            // share's (what programs kept still answers).
            for e in mine.items.values() {
                let Some(t) = theirs.by_path(&e.path) else {
                    continue;
                };
                if t.id != e.id && !theirs.items.contains_key(&e.id) {
                    self.answer_as(&e.id, &t.id);
                    changed = true;
                }
            }
        }
        // Items.
        let ids: BTreeSet<String> = theirs
            .items
            .keys()
            .chain(was.items().keys())
            .cloned()
            .collect();
        for id in ids {
            let (t, w, m) = (
                theirs.items.get(&id),
                was.items().get(&id),
                mine.items.get(&id),
            );
            if !take(t, w, m, first) {
                continue;
            }
            match t {
                Some(t) => {
                    let mut e = t.clone();
                    e.path = abs(&e.path);
                    let kind = if self.items.contains_key(&id) {
                        "changed"
                    } else {
                        "added"
                    };
                    self.put(e);
                    self.tell(kind, &id, None);
                }
                None => {
                    if self.take(&id).is_some() {
                        self.tell("removed", &id, None);
                    }
                }
            }
            changed = true;
        }
        // The trash.
        let ids: BTreeSet<String> = theirs
            .trash
            .keys()
            .chain(was.trash().keys())
            .cloned()
            .collect();
        for id in ids {
            let (t, w, m) = (
                theirs.trash.get(&id),
                was.trash().get(&id),
                mine.trash.get(&id),
            );
            if !take(t, w, m, first) {
                continue;
            }
            match t {
                Some(t) => {
                    let mut t: Trashed = t.clone();
                    t.entry.path = abs(&t.entry.path);
                    self.trash.insert(id, t);
                }
                None => {
                    self.trash.remove(&id);
                }
            }
            changed = true;
        }
        // Versions overwrites replaced.
        let ids: BTreeSet<String> = theirs
            .replaced
            .keys()
            .chain(was.replaced().keys())
            .cloned()
            .collect();
        for id in ids {
            let (t, w, m) = (
                theirs.replaced.get(&id),
                was.replaced().get(&id),
                mine.replaced.get(&id),
            );
            if !take(t, w, m, first) {
                continue;
            }
            match t {
                Some(t) => {
                    let mut r: Replaced = t.clone();
                    if let Some(p) = r.was["path"].as_str().map(abs) {
                        r.was["path"] = json!(p);
                    }
                    self.replaced.insert(id, r);
                }
                None => {
                    self.replaced.remove(&id);
                }
            }
            changed = true;
        }
        // Aliases.
        let froms: BTreeSet<String> = theirs
            .aliases
            .keys()
            .chain(was.aliases().keys())
            .cloned()
            .collect();
        for from in froms {
            let (t, w, m) = (
                theirs.aliases.get(&from),
                was.aliases().get(&from),
                mine.aliases.get(&from),
            );
            if !take(t, w, m, first) {
                continue;
            }
            match t {
                Some(to) => self.put_alias(&from, to),
                None => self.remove_alias(&from),
            }
            changed = true;
        }
        // Holders' marks on the share's items.
        let holders: BTreeSet<String> = theirs
            .marks
            .keys()
            .chain(was.marks().keys())
            .cloned()
            .collect();
        for h in holders {
            let (t, w, m) = (
                theirs.marks.get(&h),
                was.marks().get(&h),
                mine.marks.get(&h),
            );
            if !take(t, w, m, first) {
                continue;
            }
            // (Only the share's ids replaced: the holder's others are the library's. The
            // first read adds to this server's own, not yet written there.)
            let share_ids: Vec<String> = if first {
                Vec::new()
            } else {
                self.marks
                    .get(&h)
                    .into_iter()
                    .flatten()
                    .filter(|id| self.share_of_item(id).as_deref() == Some(name))
                    .cloned()
                    .collect()
            };
            let all = self.marks.entry(h).or_default();
            for id in share_ids {
                all.remove(&id);
            }
            all.extend(t.into_iter().flatten().cloned());
            changed = true;
        }
        // Two servers that took in the same new file: the one on the share stays.
        let mut by_path: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for e in self.items.values() {
            if inside(name, &e.path).is_some() {
                by_path
                    .entry(e.path.as_str())
                    .or_default()
                    .push(e.id.as_str());
            }
        }
        let twins: Vec<(String, String)> = by_path
            .into_values()
            .filter(|ids| ids.len() > 1)
            .flat_map(|ids| {
                let keep = ids
                    .iter()
                    .find(|id| theirs.items.contains_key(**id))
                    .unwrap_or(&ids[0])
                    .to_string();
                ids.into_iter()
                    .filter(|id| **id != keep)
                    .map(|id| (id.to_owned(), keep.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        for (from, keep) in twins {
            self.answer_as(&from, &keep);
            changed = true;
        }
        changed
    }

    /// Item `from` answers as item `keep` from now on (the same file, given two ids): an
    /// alias, its holders' marks moved over, told on the feed as merged.
    pub(super) fn answer_as(&mut self, from: &str, keep: &str) {
        self.take(from);
        for ids in self.marks.values_mut() {
            if ids.remove(from) {
                ids.insert(keep.to_owned());
            }
        }
        self.put_alias(from, keep);
        self.tell("merged", from, Some(json!({ "into": keep })));
    }

    /// Turns share `name`'s index on its own files on or off. On where the share has one
    /// already: its ids taken (this server's for the same files answer as them); on where
    /// it has none: made from this server's at the next write. Off: its items are kept in
    /// the library's own files from then on.
    pub fn set_shared_index(&mut self, name: &str, on: bool) -> Result<(), String> {
        let r = self.roots.get_mut(name).ok_or("no such indexed folder")?;
        if r.shared_index == on {
            return Ok(());
        }
        r.shared_index = on;
        self.shares.borrow_mut().remove(name);
        if on {
            self.follow_share(name);
        }
        Ok(())
    }

    /// Where the trash keeps the file of an item at library path `path`: the share's own
    /// trash for a share whose index is on it (so any server can put it back), else the
    /// library's.
    pub(crate) fn trash_dir_of(&self, path: &str) -> PathBuf {
        match self.share_of_path(path).and_then(|n| self.roots.get(&n)) {
            Some(r) => r.path.join(META_DIR).join(super::TRASH_DIR),
            None => self.dir.join(META_DIR).join(super::TRASH_DIR),
        }
    }

    /// Where the trash holds item `id`'s files (at library path `path` when deleted):
    /// where it would go now, else where it went when its share's index switch was the
    /// other way (turned on or off since).
    pub(crate) fn trashed_at(&self, path: &str, id: &str) -> PathBuf {
        let now = self.trash_dir_of(path).join(id);
        if now.exists() {
            return now;
        }
        let root = path
            .strip_prefix('@')
            .and_then(|r| r.split_once('/'))
            .and_then(|(n, _)| self.roots.get(n));
        let other = match root {
            Some(r) if !r.shared_index => r.path.join(META_DIR).join(super::TRASH_DIR),
            Some(_) => self.dir.join(META_DIR).join(super::TRASH_DIR),
            None => return now,
        }
        .join(id);
        if other.exists() { other } else { now }
    }
}

/// Whether a share's state `t` for one thing is taken in, `w` being what was read before
/// and `m` this server's now. `first`: nothing read before (this server's own not yet
/// written there: kept, and the share's taken where it has one).
fn take<T: PartialEq>(t: Option<&T>, w: Option<&T>, m: Option<&T>, first: bool) -> bool {
    if m == t {
        return false;
    }
    if first {
        return t.is_some();
    }
    t != w && m == w
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;

    fn dir(t: &str) -> TempDir {
        TempDir::new(&format!("lib-shared-{t}"))
    }

    /// A server indexing share `nas` as "NAS", writing on, its index kept there.
    fn server(lib: &Path, nas: &Path) -> Index {
        let mut ix = Index::open(lib);
        ix.add_root("NAS", nas).unwrap();
        ix.set_share("NAS", Some(true), None).unwrap();
        ix.set_shared_index("NAS", true).unwrap();
        ix.rescan();
        ix.save().unwrap();
        ix
    }

    fn id_of(ix: &Index, path: &str) -> String {
        ix.by_path(path).unwrap().id.clone()
    }

    /// Two servers on one share see the same ids, marks and trash; the share's part is
    /// in the share (paths relative to it), not in the libraries' own files.
    #[test]
    fn two_servers_on_one_share_see_the_same_items() {
        let (la, lb, nas) = (dir("a"), dir("b"), dir("nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        std::fs::write(nas.join("w.mp4"), b"wwww").unwrap();
        let mut a = server(&la, &nas);
        let mut b = server(&lb, &nas);
        let x = id_of(&a, "@NAS/x.mp4");
        assert_eq!(id_of(&b, "@NAS/x.mp4"), x);
        let kept = Index::load(&nas).unwrap();
        assert_eq!(kept.by_path("x.mp4").unwrap().id, x);
        assert!(Index::load(&la).is_ok_and(|i| i.part(None).items.is_empty()));

        // Marks: one server's seen by the other.
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        assert!(b.follow_shares());
        assert_eq!(b.holders(&x), vec!["show".to_owned()]);
        assert!(!b.follow_shares());

        // Deleted on one: in the share's trash; put back from the other.
        let w = id_of(&a, "@NAS/w.mp4");
        a.delete(&w, "a").unwrap();
        a.save().unwrap();
        assert!(
            nas.join(META_DIR)
                .join(super::super::TRASH_DIR)
                .join(&w)
                .is_dir()
        );
        assert!(b.follow_shares());
        assert!(b.get(&w).is_none());
        assert_eq!(b.restore(&w).unwrap().path, "@NAS/w.mp4");
        assert!(nas.join("w.mp4").is_file());
        b.save().unwrap();
        assert!(a.follow_shares());
        assert_eq!(id_of(&a, "@NAS/w.mp4"), w);
        assert!(a.trash().is_empty());

        // Started again: the share's items read from the share.
        drop(b);
        let b = Index::open(&lb);
        assert_eq!(id_of(&b, "@NAS/x.mp4"), x);
        assert_eq!(b.holders(&x), vec!["show".to_owned()]);
    }

    /// Turned on where another server's index is already on the share: this server's ids
    /// for the same files answer as the share's.
    #[test]
    fn turned_on_later_its_own_ids_become_aliases() {
        let (la, lb, nas) = (dir("adopt-a"), dir("adopt-b"), dir("adopt-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let a = server(&la, &nas);
        let x = id_of(&a, "@NAS/x.mp4");
        let mut b = Index::open(&lb);
        b.add_root("NAS", &nas).unwrap();
        b.rescan();
        let mine = id_of(&b, "@NAS/x.mp4");
        assert_ne!(mine, x);
        b.mark("show", "add", std::slice::from_ref(&mine)).unwrap();
        b.save().unwrap();
        b.set_shared_index("NAS", true).unwrap();
        assert_eq!(id_of(&b, "@NAS/x.mp4"), x);
        assert_eq!(b.resolve(&mine), x);
        assert_eq!(b.holders(&x), vec!["show".to_owned()]);
        assert!(!b.items.contains_key(&mine));
        b.save().unwrap();
        let mut a = a;
        assert!(a.follow_shares());
        assert_eq!(a.resolve(&mine), x);
        assert_eq!(a.holders(&x), vec!["show".to_owned()]);
    }

    /// A change this server made and hasn't written yet isn't undone by another's
    /// earlier one: written after it (the last writer wins); a write while behind waits.
    #[test]
    fn this_servers_unwritten_change_wins() {
        let (la, lb, nas) = (dir("last-a"), dir("last-b"), dir("last-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        std::fs::write(nas.join("y.mp4"), b"yyyy").unwrap();
        let mut a = server(&la, &nas);
        let mut b = server(&lb, &nas);
        let (x, y) = (id_of(&a, "@NAS/x.mp4"), id_of(&a, "@NAS/y.mp4"));
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        b.follow_shares();

        a.mark("show", "remove", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        b.mark("show", "add", std::slice::from_ref(&y)).unwrap();
        // (Behind: not written over the other's.)
        b.save().unwrap();
        assert!(Index::load(&nas).unwrap().holders(&x).is_empty());
        b.follow_shares();
        let mut both = b.marks["show"].iter().cloned().collect::<Vec<_>>();
        both.sort();
        let mut want = vec![x.clone(), y.clone()];
        want.sort();
        assert_eq!(both, want);
        assert!(a.follow_shares());
        assert_eq!(a.holders(&x), vec!["show".to_owned()]);
        assert_eq!(a.holders(&y), vec!["show".to_owned()]);
    }

    /// A new file both servers took in before either read the other's: the id written
    /// first stays; the other's answers as it, on both.
    #[test]
    fn a_file_both_took_in_keeps_one_id() {
        let (la, lb, nas) = (dir("twin-a"), dir("twin-b"), dir("twin-nas"));
        let mut a = server(&la, &nas);
        let mut b = server(&lb, &nas);
        std::fs::write(nas.join("z.mp4"), b"zzzz").unwrap();
        a.rescan();
        a.save().unwrap();
        b.rescan();
        let (za, zb) = (id_of(&a, "@NAS/z.mp4"), id_of(&b, "@NAS/z.mp4"));
        assert_ne!(za, zb);
        assert!(b.follow_shares());
        assert_eq!(id_of(&b, "@NAS/z.mp4"), za);
        assert_eq!(b.resolve(&zb), za);
        assert_eq!(b.items.len(), 1);
        assert!(a.follow_shares());
        assert_eq!(a.resolve(&zb), za);
        assert_eq!(a.items.len(), 1);
    }

    /// A lock left by a server that stopped is taken over; a live one is waited for.
    #[test]
    fn a_stale_lock_is_taken_over() {
        let (la, nas) = (dir("lock-a"), dir("lock-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let mut a = server(&la, &nas);
        let lock = nas.join(META_DIR).join(LOCK_FILE);
        std::fs::write(&lock, b"gone").unwrap();
        let old = SystemTime::now() - LOCK_STALE - Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let x = id_of(&a, "@NAS/x.mp4");
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        assert!(!lock.exists());
        assert_eq!(
            Index::load(&nas).unwrap().holders(&x),
            vec!["show".to_owned()]
        );

        let held = Lock::take(&nas).unwrap();
        let t = Instant::now();
        assert!(Lock::take(&nas).is_err_and(|e| e.kind() == io::ErrorKind::TimedOut));
        assert!(t.elapsed() >= LOCK_WAIT);
        drop(held);
        assert!(!lock.exists());
    }

    /// A lock held through a long write is kept fresh: not taken for a stale one.
    #[test]
    fn a_held_lock_is_kept_fresh() {
        let nas = dir("fresh-nas");
        let held = Lock::take(&nas).unwrap();
        let (meta, lock) = (nas.join(META_DIR), nas.join(META_DIR).join(LOCK_FILE));
        let old = SystemTime::now() - LOCK_STALE - Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(stale(&meta, &lock));
        std::thread::sleep(LOCK_REFRESH * 4);
        assert!(!stale(&meta, &lock));
        drop(held);
        assert!(!lock.exists());
    }

    /// A share whose folder is suddenly empty (not mounted): its items kept, nothing
    /// written onto the disk under it; what changed meanwhile written once it's back.
    #[test]
    fn an_emptied_share_is_taken_for_one_not_mounted() {
        let (la, nas, away) = (
            dir("unmounted-a"),
            dir("unmounted-nas"),
            dir("unmounted-away"),
        );
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let mut a = server(&la, &nas);
        let x = id_of(&a, "@NAS/x.mp4");
        let move_all = |from: &Path, to: &Path| {
            for e in std::fs::read_dir(from).unwrap() {
                let e = e.unwrap();
                std::fs::rename(e.path(), to.join(e.file_name())).unwrap();
            }
        };
        move_all(&nas, &away);
        a.rescan();
        assert_eq!(id_of(&a, "@NAS/x.mp4"), x);
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        a.follow_shares();
        assert!(super::super::empty_dir(&nas));

        move_all(&away, &nas);
        a.follow_shares();
        assert_eq!(
            Index::load(&nas).unwrap().holders(&x),
            vec!["show".to_owned()]
        );
    }
}
