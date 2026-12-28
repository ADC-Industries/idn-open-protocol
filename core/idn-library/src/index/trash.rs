//! Folders, indexed shares, the library's settings, deletes, replaced versions and the trash.

use super::*;

/// What a protected item is refused with: then who protected it.
pub const PROTECTED: &str = "protected";

/// Whether object `key` is what an item is archived as under `under`: that object itself, or
/// one of a recording's (`KEY/FILE`).
pub(crate) fn is_object_of(key: &str, under: &str) -> bool {
    key.strip_prefix(under)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Refused for entry `e` when it is protected ([`Entry::protected`]): it can't be
/// deleted, replaced, merged away or removed by a rule until unprotected.
pub(crate) fn protected_refusal(e: &Entry) -> Result<(), String> {
    match &e.protected {
        Some(p) => Err(format!(
            "{PROTECTED}: kept by {} (unprotect it first)",
            if p.by.is_empty() {
                "the library"
            } else {
                p.by.as_str()
            }
        )),
        None => Ok(()),
    }
}

/// A look at whether an item is a recording still being made ([`Index::growing_look`]).
pub(crate) enum GrowingLook {
    /// A recording's folder.
    Folder(Option<PathBuf>),
    /// A file, by the library's folder and its path in it.
    File(PathBuf, String),
}

impl GrowingLook {
    /// Whether it is, looked at now.
    pub(crate) fn now(&self) -> bool {
        match self {
            GrowingLook::Folder(d) => d.as_deref().is_some_and(crate::recording::growing),
            GrowingLook::File(dir, path) => crate::recording::path_growing(dir, path),
        }
    }
}

impl Index {
    /// Refused for entry `e`, a recording still being made ([`crate::recording::growing`],
    /// [`crate::recording::path_growing`]).
    pub(crate) fn not_growing(&self, e: &Entry) -> Result<(), String> {
        if self.growing_look(e).now() {
            return Err(crate::recording::GROWING.into());
        }
        Ok(())
    }

    /// Where to look whether entry `e` is a recording still being made, for a look with the
    /// index let go.
    pub(crate) fn growing_look(&self, e: &Entry) -> GrowingLook {
        if e.kind == crate::recording::KIND {
            GrowingLook::Folder(self.full(&e.path))
        } else {
            GrowingLook::File(self.dir.clone(), e.path.clone())
        }
    }

    /// Refused for library path `path` in an indexed folder that isn't there now
    /// ([`Root::there`]), or is [`out`](Self::out) of reach: a change to it would be made on
    /// the disk under its mount point.
    pub(crate) fn share_here(&self, path: &str) -> Result<(), String> {
        let Some(rest) = path.strip_prefix('@') else {
            return Ok(());
        };
        let n = rest.split_once('/').map_or(rest, |(n, _)| n);
        match self.roots.get(n) {
            None => Ok(()),
            Some(r) => {
                let why = self.out(n).or_else(|| {
                    let root = r.clone();
                    let look = move || {
                        let mounted = root.mounted();
                        Ok((mounted, mounted && empty_dir(&root.path)))
                    };
                    let why = match self.reached(&[&r.path], look) {
                        Err(_) => reach::NO_ANSWER,
                        Ok((false, _)) => reach::NOT_MOUNTED,
                        // (One with nothing in it is the share itself while it has no items.)
                        Ok((_, true)) if self.has_items_in(n) => reach::NOT_MOUNTED,
                        Ok(_) => return None,
                    };
                    Some(why.to_owned())
                });
                match why {
                    Some(w) => Err(r.away(n, &w)),
                    None => Ok(()),
                }
            }
        }
    }

    /// Whether any item's file is in indexed folder `name`.
    pub(super) fn has_items_in(&self, name: &str) -> bool {
        self.items.values().any(|e| {
            e.archived.is_none()
                && e.path
                    .strip_prefix('@')
                    .and_then(|p| p.split_once('/'))
                    .is_some_and(|(n, _)| n == name)
        })
    }

    /// Where folder `folder` is (its place on disk, its library path): the library's own
    /// (made safe), or `@NAME/…` in an indexed folder with its write switch on. Never in a
    /// recording's folder (its files are the recording's own).
    pub(crate) fn folder_place(&self, folder: &str) -> Result<(PathBuf, String), String> {
        use crate::server::{FOLDER_RULE, safe_folder};
        let folder = folder.trim_start_matches('/');
        let Some(rest) = folder.strip_prefix('@') else {
            let f = safe_folder(folder).ok_or(FOLDER_RULE)?;
            // (A recording is a folder directly in `Recordings/`: that one, or one in it.)
            let mut parts = f.splitn(3, '/');
            if parts.next() == Some(crate::recording::FOLDER)
                && let Some(n) = parts.next()
                && crate::recording::is_recording(&self.dir.join(crate::recording::FOLDER).join(n))
            {
                return Err("folder: inside a recording (its files are its own)".into());
            }
            let at = self.dir.join(&f);
            self.stays_in(&at).map_err(|e| e.to_string())?;
            return Ok((at, f));
        };
        let (n, sub) = rest.split_once('/').unwrap_or((rest, ""));
        let r = self
            .roots
            .get(n)
            .ok_or_else(|| format!("no indexed folder {n}"))?;
        if !r.write {
            return Err(READ_ONLY_SHARE.into());
        }
        self.share_here(folder)?;
        let sub = safe_folder(sub).ok_or(FOLDER_RULE)?;
        let lib = if sub.is_empty() {
            format!("@{n}")
        } else {
            format!("@{n}/{sub}")
        };
        let at = r.path.join(&sub);
        self.stays_in(&at).map_err(|e| e.to_string())?;
        Ok((at, lib))
    }

    /// Refused when the place `at`, in the library's own folder or an indexed one by its
    /// name, is led out of it by a link on the way. (Whoever may put files in the media folder
    /// may put a link there: the library wrote through it with its own rights, more than
    /// theirs where it runs as the system's service.)
    pub(crate) fn stays_in(&self, at: &Path) -> std::io::Result<()> {
        let base = std::iter::once(&self.dir)
            .chain(self.roots.values().map(|r| &r.path))
            .find(|b| at.starts_with(b));
        if let Some(b) = base {
            let (b, p) = (b.clone(), at.to_owned());
            if self.reached(&[at], move || Ok(idn_common::fsutil::stays_inside(&b, &p)))? {
                return Ok(());
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{}: a link leads out of the library's folder", at.display()),
        ))
    }

    /// The folder `at` ([`stays_in`](Self::stays_in)) made if missing.
    pub(crate) fn make_folder(&self, at: &Path) -> std::io::Result<()> {
        self.stays_in(at)?;
        let p = at.to_owned();
        self.reached(&[at], move || {
            let new: Vec<&Path> = p.ancestors().take_while(|d| !d.exists()).collect();
            std::fs::create_dir_all(&p)?;
            // (On the disk too, as what is moved into it: not every share can.)
            for d in new.iter().filter_map(|d| d.parent()) {
                let _ = idn_common::fsutil::sync_dir(d);
            }
            Ok(())
        })
    }

    /// Sets indexed folder `name`'s switches (those given): `write` (the library may
    /// move, delete, merge and upload there) and `all_files` (every file an item, not
    /// only media; looked at again at once). Whether the folder needs looking at again.
    pub fn set_share(
        &mut self,
        name: &str,
        write: Option<bool>,
        all_files: Option<bool>,
    ) -> Result<bool, String> {
        let r = self.roots.get_mut(name).ok_or("no such indexed folder")?;
        if let Some(w) = write {
            r.write = w;
        }
        let rescan = all_files.is_some_and(|a| a != r.all_files);
        if let Some(a) = all_files {
            r.all_files = a;
        }
        Ok(rescan)
    }

    /// The folders indexed in place, by name.
    pub fn roots(&self) -> &BTreeMap<String, Root> {
        &self.roots
    }

    /// Indexes the folder `path` (a NAS share, a full path) in place as `name`: its files
    /// get ids and SHA-256s like any item, listed as `@NAME/…`, never moved, uploaded into
    /// or deleted by the library (read-only). Looked at at the next rescan.
    pub fn add_root(&mut self, name: &str, path: &Path) -> Result<(), String> {
        self.add_root_seen(name, path, reach::folder_at(path))
    }

    /// [`add_root`](Self::add_root), the folder looked at already ([`reach::folder_at`]): the
    /// disk isn't asked here.
    pub(crate) fn add_root_seen(
        &mut self,
        name: &str,
        path: &Path,
        found: Option<Option<PathBuf>>,
    ) -> Result<(), String> {
        if !root_name_ok(name) {
            return Err("name: 1–32 letters, digits, - or _".into());
        }
        let Some(mount) = found else {
            return Err(format!("{}: not a folder (a full path)", path.display()));
        };
        if path.starts_with(&self.dir) || self.dir.starts_with(path) {
            return Err("an indexed folder can't hold the library or be inside it".into());
        }
        self.silent.remove(name);
        self.lost.remove(name);
        self.unmounted.remove(name);
        self.roots.insert(
            name.to_owned(),
            Root {
                path: path.to_owned(),
                mount,
                ..Default::default()
            },
        );
        Ok(())
    }

    /// Stops indexing folder `name`: its items leave the catalog (their files untouched).
    pub fn remove_root(&mut self, name: &str) -> Result<(), String> {
        self.roots.remove(name).ok_or("no such indexed folder")?;
        self.shares.borrow_mut().remove(name);
        self.silent.remove(name);
        self.lost.remove(name);
        self.unmounted.remove(name);
        let prefix = format!("@{name}/");
        let gone: Vec<String> = self
            .items
            .values()
            .filter(|e| e.path.starts_with(&prefix))
            .map(|e| e.id.clone())
            .collect();
        for id in gone {
            self.take(&id);
            self.note("removed", &id);
        }
        Ok(())
    }

    /// Days a deleted item stays in the trash.
    pub fn trash_days(&self) -> u64 {
        if self.trash_days == 0 {
            TRASH_DAYS
        } else {
            self.trash_days
        }
    }

    /// Sets how long deleted items stay in the trash (1–365 days).
    pub fn set_trash_days(&mut self, days: u64) -> Result<(), String> {
        if !(1..=365).contains(&days) {
            return Err("trash days: 1 to 365".into());
        }
        self.trash_days = days;
        Ok(())
    }

    /// The preview copies' settings ([`crate::proxy`]).
    pub fn previews(&self) -> crate::proxy::Previews {
        self.previews
    }

    /// Changes the preview copies' settings: those `v` gives (`{"on"?, "height"?,
    /// "kbps"?}`), checked ([`crate::proxy::Previews::with`]).
    pub fn set_previews(&mut self, v: &Value) -> Result<(), String> {
        self.previews = self.previews.with(v)?;
        Ok(())
    }

    /// Whether recordings a video switcher made are in the library's cloud backup, as every
    /// other item is (by default).
    pub fn backup_switcher_recordings(&self) -> bool {
        !self.switcher_recordings_out
    }

    /// Sets [`backup_switcher_recordings`](Self::backup_switcher_recordings).
    pub fn set_backup_switcher_recordings(&mut self, on: bool) {
        self.switcher_recordings_out = !on;
    }

    /// Deletes item `id` (by `by`) into the trash: refused while anyone holds it in use
    /// (named in the error; [`delete_in_use`](Self::delete_in_use) overrides that).
    pub fn delete(&mut self, id: &str, by: &str) -> Result<(), String> {
        self.may_delete(id, None)?;
        let id = &self.resolve(id).to_owned();
        self.move_to_trash(id, by, "removed")?;
        crate::filekinds::after_delete(self, id, by);
        Ok(())
    }

    /// Deletes item `id` although it is held in use (overriding
    /// needs a verification): `confirm` must be the item's file name or its id, typed
    /// back. Into the trash like any delete (restorable, still marked); its holders see
    /// `removed_in_use`. The holders overridden, for the audit.
    pub fn delete_in_use(
        &mut self,
        id: &str,
        by: &str,
        confirm: &str,
    ) -> Result<Vec<String>, String> {
        self.may_delete(id, Some(confirm))?;
        let id = &self.resolve(id).to_owned();
        let holders = self.holders(id);
        let kind = if holders.is_empty() {
            "removed"
        } else {
            "removed_in_use"
        };
        self.move_to_trash(id, by, kind)?;
        crate::filekinds::after_delete(self, id, by);
        Ok(holders)
    }

    /// Refused while item `id` is held in use and nothing is typed back for it (`confirm`),
    /// or something else than its file's name or its id is.
    pub(crate) fn may_delete(&self, id: &str, confirm: Option<&str>) -> Result<(), String> {
        let id = self.resolve(id);
        let Some(typed) = confirm else {
            let holders = self.holders(id);
            if holders.is_empty() {
                return Ok(());
            }
            return Err(format!(
                "in use by {} (deleting it anyway needs its name typed back)",
                holders.join(", ")
            ));
        };
        let e = self.items.get(id).ok_or("no such item")?;
        let name = e.path.rsplit('/').next().unwrap_or(&e.path);
        let typed = typed.trim();
        if typed.is_empty() || (typed != name && typed != id) {
            return Err(format!(
                "to delete an item in use, type its name ({name}) or id back"
            ));
        }
        Ok(())
    }

    /// Item `id`, when the library may move its file into the trash.
    pub(crate) fn may_trash(&self, id: &str) -> Result<Entry, String> {
        let e = self.items.get(id).cloned().ok_or("no such item")?;
        protected_refusal(&e)?;
        if !self.may_write(&e.path) {
            return Err(READ_ONLY_SHARE.to_owned() + ": delete it there");
        }
        self.not_growing(&e)?;
        Ok(e)
    }

    pub(crate) fn move_to_trash(
        &mut self,
        id: &str,
        by: &str,
        kind: &'static str,
    ) -> Result<(), String> {
        let e = self.may_trash(id)?;
        // An archived item has no file here: its object stays in the bucket for the
        // trash's days, then goes ([`crate::archive`]). An archived recording's folder
        // (its small files), if it is still there, goes into the trash as any recording's.
        let folder_here =
            e.kind == crate::recording::KIND && self.full(&e.path).is_some_and(|d| d.is_dir());
        let trashed = Trashed {
            entry: e.clone(),
            at: idn_common::epoch::secs(),
            by: by.to_owned(),
            merged: None,
        };
        if e.archived.is_none() || folder_here {
            self.share_here(&e.path)?;
            let into = self.trash_dir_of(&e.path).join(id);
            self.make_folder(&into).map_err(|x| x.to_string())?;
            let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
            let from = self.full(&e.path).ok_or("no such folder")?;
            if let Err(x) = self.move_to_trash_dir(&from, &into.join(name)) {
                self.note_late(&x, &e.path, late::Late::Trashed(trashed));
                self.remove_empty(&into);
                return Err(x.to_string());
            }
        }
        self.take(id);
        self.trash.insert(id.to_owned(), trashed);
        self.note(kind, id);
        Ok(())
    }

    /// Keeps `was` (an item's or set's JSON as kept) as the version an overwrite of `of`
    /// by `by` replaced: its id.
    pub(crate) fn keep_replaced(
        &mut self,
        what: &str,
        of: &str,
        mut was: Value,
        by: &str,
    ) -> String {
        // (Its copy in the bucket isn't this version's: one of bytes the item has no more is a
        // version of its own, [`keep_old_copy`](Self::keep_old_copy).)
        if let Some(o) = was.as_object_mut() {
            o.remove("copy");
        }
        let id = new_id();
        self.replaced.insert(
            id.clone(),
            Replaced {
                id: id.clone(),
                what: what.to_owned(),
                of: of.to_owned(),
                was,
                at: idn_common::epoch::secs(),
                by: by.to_owned(),
                since: None,
            },
        );
        id
    }

    /// The versions overwrites replaced (of `of` only, when given), newest first.
    pub fn replaced(&self, of: Option<&str>) -> Vec<&Replaced> {
        let mut r: Vec<&Replaced> = self
            .replaced
            .values()
            .filter(|r| of.is_none_or(|o| r.of == o))
            .collect();
        r.sort_by_key(|r| std::cmp::Reverse(r.at));
        r
    }

    /// The trash, newest first.
    pub fn trash(&self) -> Vec<Trashed> {
        let mut t: Vec<Trashed> = self.trash.values().cloned().collect();
        t.sort_by_key(|x| std::cmp::Reverse(x.at));
        t
    }

    /// Puts item `id` back where it was (beside it, "NAME (2)", if that place is taken),
    /// with its id.
    pub fn restore(&mut self, id: &str) -> Result<Entry, String> {
        let t = self.trash.get(id).cloned().ok_or("not in the trash")?;
        // (An indexed folder's item goes back there while its write switch is on, else
        // into the library's own folder. An archived one has no file to move: its place
        // again, or beside one that took it.)
        let folder_kept = t.entry.kind == crate::recording::KIND && {
            let name = t.entry.path.rsplit('/').next().unwrap_or(&t.entry.path);
            self.trashed_at(&t.entry.path, id).join(name).exists()
        };
        let path = match &t.entry.archived {
            Some(_) if !folder_kept => {
                let path = &t.entry.path;
                let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
                let into = self
                    .full(folder)
                    .ok_or("its indexed folder is no longer indexed")?;
                self.free_path(folder, &into, name)
                    .map_err(|x| x.to_string())?
            }
            _ => self.put_back(&t, "")?,
        };
        Ok(self.back_from_trash(&t, path))
    }

    /// Trashed item `t`, not a merged one, whose file is at library path `path` again (or that
    /// has none), an item again.
    pub(super) fn back_from_trash(&mut self, t: &Trashed, path: String) -> Entry {
        let mut e = t.entry.clone();
        e.path = path;
        self.trash.remove(&e.id);
        self.put(e.clone());
        self.note("added", &e.id);
        crate::filekinds::after_restore(self, &e.id, t.at, &t.by);
        e
    }

    /// Whether what went into the trash `at` (Unix seconds) is past its days: this library's
    /// ([`trash_days`](Self::trash_days)), or for what `share`'s index keeps, the longest of
    /// the servers that may write there. (The shortest was gone by: a server set to one day
    /// emptied the trash of one set to a month.)
    fn past_its_days(&self, share: Option<&str>, at: u64) -> bool {
        let past = |days: u64| at < idn_common::epoch::secs().saturating_sub(days * 86_400);
        past(self.trash_days()) && share.is_none_or(|n| self.share_trash_days(n).is_some_and(past))
    }

    /// Trash older than its days removed for good. That of an indexed folder whose index is
    /// kept on it is emptied only by servers that may write there, once it is past the days of
    /// each of them.
    ///
    /// What is kept by count ([`Replaced::by_count`]) goes once that many days were counted
    /// since a purge first found it. The objects of an item's old bytes are noted to be deleted
    /// then. Whether the index is to be written: something went, or time was counted.
    pub fn purge_trash(&mut self) -> bool {
        let before = (self.trash.len(), self.replaced.len());
        let counted = self.count_trash_age(idn_common::epoch::secs());
        // (An archived item leaves the trash in the write that notes its object to be
        // deleted: [`crate::archive`].)
        let ids: Vec<(String, PathBuf)> = self
            .trash
            .iter()
            .filter(|(_, t)| {
                let share = self.share_of_path(&t.entry.path);
                t.entry.archived.is_none() && self.past_its_days(share.as_deref(), t.at)
            })
            .map(|(id, t)| (id.clone(), self.trashed_at(&t.entry.path, id)))
            .collect();
        let mut kept = 0;
        // (One of an indexed folder out of reach waits for it: where its files are can't be
        // looked at.)
        let ids = ids.into_iter().filter(|(id, _)| {
            let away = self
                .trash
                .get(id)
                .is_some_and(|t| self.path_out(&t.entry.path));
            kept += usize::from(away);
            !away
        });
        let ids: Vec<(String, PathBuf)> = ids.collect();
        for (id, dir) in ids {
            if self.removed_for_good(&dir) {
                // (Its copy in the bucket is deleted after it.)
                let copy = self.trash.remove(&id).and_then(|t| t.entry.copy);
                if let Some(a) = copy {
                    self.let_go_of_copy(&a, &id);
                }
            } else {
                kept += 1;
            }
        }
        // (An item's bytes kept as a version go with it.)
        let old: Vec<String> = self
            .replaced
            .values()
            .filter(|r| {
                if r.by_count() {
                    let kept = |since: u64| self.trash_age.counted.saturating_sub(since);
                    return r
                        .since
                        .is_some_and(|s| kept(s) >= self.trash_days() * 86_400);
                }
                let share = (r.what == "item")
                    .then(|| {
                        let path = r.was["path"].as_str().unwrap_or("");
                        self.share_of_item(&r.of)
                            .or_else(|| self.share_of_path(path))
                    })
                    .flatten();
                self.past_its_days(share.as_deref(), r.at)
            })
            .map(|r| r.id.clone())
            .collect();
        for id in old {
            if self.drop_version_file(&id) {
                if let Some(r) = self.replaced.remove(&id) {
                    self.let_go_of_stored(&r);
                }
            } else {
                kept += 1;
            }
        }
        if kept > 0 {
            idn_open_protocol::log::log(&format!(
                "library: {kept} files past the trash's days can't be removed now: tried again in \
                 an hour"
            ));
        }
        counted || before != (self.trash.len(), self.replaced.len())
    }

    /// The time since the last count added to the trash's age, the clock at `now`, and the days
    /// of what has come since begun. Whether the index is to be written; nothing is counted
    /// while nothing is kept by it.
    pub(crate) fn count_trash_age(&mut self, now: u64) -> bool {
        let was = self.trash_age;
        if !self.replaced.values().any(Replaced::by_count) {
            self.trash_age = TrashAge::default();
            return self.trash_age != was;
        }
        self.trash_age.count(now);
        let counted = self.trash_age.counted;
        for r in self.replaced.values_mut().filter(|r| r.by_count()) {
            r.since.get_or_insert(counted);
        }
        true
    }

    /// The system clock jumped, and is at `now`: what it jumped by is no time in the trash.
    /// Whether the index is to be written.
    pub(crate) fn clock_jumped(&mut self, now: u64) -> bool {
        let counts = self.trash_age.seen != 0;
        if counts {
            self.trash_age.seen = now;
        }
        counts
    }

    /// The objects of version `r` ([`Replaced::in_store`]), which is no longer kept, noted to be
    /// deleted where they are: those that are this library's to delete.
    fn let_go_of_stored(&mut self, r: &Replaced) {
        let Some((a, place)) = r.stored() else {
            return;
        };
        if !self.may_delete_object(&a, "") {
            return;
        }
        let place = place.or_else(|| self.archive_place.clone());
        for key in objects_of(&a) {
            self.note_unneeded(key, place.clone());
        }
    }

    /// The trash's folder `dir` of one item removed: whether it is gone. One not found on a
    /// share that isn't there isn't. (Forgotten all the same, its files stayed on the share
    /// for ever.) Nor one on a share out of reach, or that doesn't answer: tried again later.
    pub(crate) fn removed_for_good(&self, dir: &Path) -> bool {
        let gone = |dir: &Path, there: &dyn Fn() -> bool| match std::fs::remove_dir_all(dir) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => there(),
            Err(_) => false,
        };
        let share = self.roots.iter().find(|(_, r)| dir.starts_with(&r.path));
        let Some((name, root)) = share else {
            return gone(dir, &|| true);
        };
        if self.out(name).is_some() {
            return false;
        }
        let (dir, root) = (dir.to_owned(), root.clone());
        let share = root.path.clone();
        reach::within(&share, move |_| gone(&dir, &|| root.there())).unwrap_or(false)
    }

    /// Whether library path `path` is in an indexed folder [`out`](Self::out) of reach.
    pub(crate) fn path_out(&self, path: &str) -> bool {
        path.strip_prefix('@')
            .and_then(|p| p.split_once('/'))
            .is_some_and(|(n, _)| self.out(n).is_some())
    }

    /// What was deleted or replaced while the clock had no date yet (a machine whose clock
    /// lost its time starts years ago) dated `now`: its days in the trash begin. Whether there
    /// was any.
    pub(crate) fn date_the_undated(&mut self, now: u64) -> bool {
        /// The start of 2024: before any of this software ran.
        const DATED: u64 = 1_704_067_200;
        if now < DATED {
            return false;
        }
        let mut any = false;
        let at = self.trash.values_mut().map(|t| &mut t.at);
        for at in at.chain(self.replaced.values_mut().map(|r| &mut r.at)) {
            if *at < DATED {
                *at = now;
                any = true;
            }
        }
        any
    }

    /// The archived items in the trash longer than its days: (id, where its bytes are),
    /// for their objects to be deleted ([`crate::archive`]).
    pub(crate) fn archived_trash_due(&self) -> Vec<(String, Archived)> {
        self.trash
            .iter()
            .filter(|(_, t)| {
                let share = self.share_of_path(&t.entry.path);
                self.past_its_days(share.as_deref(), t.at)
            })
            .filter_map(|(id, t)| Some((id.clone(), t.entry.archived.clone()?)))
            .collect()
    }

    /// Whether an item but `id`, here, in the trash or kept aside, is archived or has its copy
    /// under `key`, or `key` is one of the objects of a recording that is or has; or a version
    /// kept in the bucket is under it ([`Replaced::in_store`]), whatever item's.
    /// (Kept aside: an archived recording of a copy, until its small files are here. Its
    /// sound could be deleted with the trash's entry of it during a long restore.)
    pub(crate) fn holds_object(&self, key: &str, id: &str) -> bool {
        self.items
            .values()
            .chain(self.trash.values().map(|t| &t.entry))
            .chain(self.gone.iter().map(|(e, ..)| e))
            .any(|e| {
                e.id != id
                    && [&e.archived, &e.copy]
                        .into_iter()
                        .flatten()
                        .any(|a| is_object_of(key, &a.key))
            })
            || self.replaced.values().any(|r| {
                r.in_store()
                    && r.was["store"]["key"]
                        .as_str()
                        .is_some_and(|of| is_object_of(key, of))
            })
    }

    /// Whether the object (a recording's: each of its objects) that `a` names, item `id`'s,
    /// may be deleted once `id` needs it no more: not one of an item taken from a copy of a
    /// library ([`Archived::from_copy`]), which may be the only copy another library has,
    /// nor one another item, here, in the trash or kept aside, is archived under too.
    pub(crate) fn may_delete_object(&self, a: &Archived, id: &str) -> bool {
        !a.from_copy && !self.holds_object(&a.key, id)
    }

    /// The object `key`, in `place`, is needed no more: noted to be deleted.
    pub(crate) fn note_unneeded(&mut self, key: String, place: Option<ObjectPlace>) {
        self.note_unneeded_of(key, place, None);
    }

    /// [`note_unneeded`](Self::note_unneeded), deleted only while item `item` has its bytes
    /// elsewhere ([`has_its_bytes`](Self::has_its_bytes)).
    pub(super) fn note_unneeded_of(
        &mut self,
        key: String,
        place: Option<ObjectPlace>,
        item: Option<String>,
    ) {
        let u = Unneeded { key, place, item };
        self.unneeded.insert(u.name(), u);
    }

    /// The object `key`, in `place`, is about to be sent for item `id`: noted as needed no
    /// more until the item is marked as archived under it ([`sent`](Self::sent)). (A program
    /// that ended between the two left the object in the bucket for good.)
    pub(crate) fn note_sending(&mut self, key: String, place: ObjectPlace, id: &str) {
        let u = Unneeded {
            key,
            place: Some(place),
            item: Some(id.to_owned()),
        };
        self.unneeded.insert(u.name(), u);
    }

    /// The object `key`, in `place`, isn't noted any more: it is an item's now, or not there.
    pub(crate) fn sent(&mut self, key: String, place: ObjectPlace) {
        let u = Unneeded {
            key,
            place: Some(place),
            item: None,
        };
        self.unneeded.remove(&u.name());
    }

    /// Whether item `id` has its bytes elsewhere than in an object that was being sent for it
    /// when the program ended, or that was its copy until it was let go of: its file here or
    /// in the trash, or an object it is archived under. `Some(false)`: the item isn't known
    /// here (that object may be the only copy of another library's). `None`: not to be said
    /// now (its file isn't to be seen).
    pub(crate) fn has_its_bytes(&self, id: &str) -> Option<bool> {
        let there = |e: &Entry, at: Option<PathBuf>| {
            if e.archived.is_some() || e.copy.is_some() {
                return Some(true);
            }
            let (at, was) = (at?, (e.size, e.mtime));
            let recording = e.kind == crate::recording::KIND;
            let as_kept = move |_: &reach::Steps| {
                if recording {
                    crate::recording::stat(&at).is_ok_and(|(size, _)| size == was.0)
                } else {
                    std::fs::metadata(&at).is_ok_and(|m| (m.len(), mtime_of(&m)) == was)
                }
            };
            self.on_disk(&e.path, as_kept).filter(|kept| *kept)
        };
        if let Some(e) = self.get(id) {
            there(e, self.full(&e.path))
        } else if let Some(t) = self.trash.get(id) {
            // (In a folder of its own there, under its name.)
            let name = t.entry.path.rsplit('/').next().unwrap_or(&t.entry.path);
            let at = self.trashed_at(&t.entry.path, id).join(name);
            there(&t.entry, Some(at))
        } else if self.gone.iter().any(|(e, ..)| e.id == id) {
            None
        } else {
            Some(false)
        }
    }

    /// The objects noted, or kept as versions, while the library had no archive set are in
    /// `place`. Whether there were any.
    pub(crate) fn place_unneeded(&mut self, place: &ObjectPlace) -> bool {
        let mut kept = false;
        for r in self.replaced.values_mut().filter(|r| r.in_store()) {
            let store = &mut r.was["store"];
            if store["location"].is_null() {
                store["location"] = json!(place.0);
                store["folder"] = json!(place.1);
                kept = true;
            }
        }
        let (none, placed): (Vec<_>, Vec<_>) = std::mem::take(&mut self.unneeded)
            .into_values()
            .partition(|u| u.place.is_none());
        self.unneeded = placed.into_iter().map(|u| (u.name(), u)).collect();
        let any = kept || !none.is_empty();
        for u in none {
            self.note_unneeded_of(u.key, Some(place.clone()), u.item);
        }
        any
    }

    /// An id no item here has or had lately.
    pub(super) fn unused_id(&self) -> String {
        loop {
            let id = new_id();
            if !self.known(&id) && !self.gone.iter().any(|(g, ..)| g.id == id) {
                return id;
            }
        }
    }

    /// The deleted item `id` in the trash given another id, its own free for the item of
    /// a copy coming back ([`Index::expect_back`]): restorable from the trash as before,
    /// with its title, tags and data; what was attached to it and deleted with it is
    /// attached to it still. Whether it was: not one merged into another item (its id
    /// answers as that one), nor one whose file can't be moved in the trash now.
    pub(super) fn free_trashed_id(&mut self, id: &str) -> bool {
        let Some(t) = self.trash.get(id).filter(|t| t.merged.is_none()).cloned() else {
            return false;
        };
        let new = self.unused_id();
        let from = self.trashed_at(&t.entry.path, id);
        let (old, to) = (from.clone(), from.with_file_name(&new));
        let moved = self.reached(&[&from], move || {
            if old.exists() {
                std::fs::rename(&old, &to)?;
            }
            Ok(())
        });
        if let Err(e) = moved {
            idn_open_protocol::log::log(&format!(
                "library: {}: not given another id in the trash: {e}",
                from.display()
            ));
            return false;
        }
        self.trash.remove(id);
        for a in self.trash.values_mut() {
            if a.entry.attached_to.as_deref() == Some(id)
                && crate::filekinds::went_together(a, t.at, &t.by)
            {
                a.entry.attached_to = Some(new.clone());
            }
        }
        let (at, by) = (t.at, t.by);
        let entry = Entry {
            id: new.clone(),
            ..t.entry
        };
        self.trash.insert(
            new.clone(),
            Trashed {
                entry,
                at,
                by,
                merged: None,
            },
        );
        self.note("removed", &new);
        true
    }

    /// The bytes the library's items and trash take (items' bytes kept as versions count
    /// as trash).
    pub fn bytes(&self) -> u64 {
        self.items.values().map(|e| e.size).sum::<u64>()
            + self.trash.values().map(|t| t.entry.size).sum::<u64>()
            + self
                .replaced
                .values()
                .filter(|r| r.file())
                .map(|r| r.was["size"].as_u64().unwrap_or(0))
                .sum::<u64>()
    }
}
