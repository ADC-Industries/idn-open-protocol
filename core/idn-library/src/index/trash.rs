//! Folders, indexed shares, the library's settings, deletes, replaced versions and the trash.

use super::*;

/// What a protected item is refused with: then who protected it.
pub const PROTECTED: &str = "protected";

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

impl Index {
    /// Refused for entry `e`, a recording still being made ([`crate::recording::growing`]).
    pub(crate) fn not_growing(&self, e: &Entry) -> Result<(), String> {
        let growing = e.kind == crate::recording::KIND
            && self
                .full(&e.path)
                .is_some_and(|d| crate::recording::growing(&d));
        if growing {
            return Err(crate::recording::GROWING.into());
        }
        Ok(())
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
            return Ok((self.dir.join(&f), f));
        };
        let (n, sub) = rest.split_once('/').unwrap_or((rest, ""));
        let r = self
            .roots
            .get(n)
            .ok_or_else(|| format!("no indexed folder {n}"))?;
        if !r.write {
            return Err(READ_ONLY_SHARE.into());
        }
        let sub = safe_folder(sub).ok_or(FOLDER_RULE)?;
        let lib = if sub.is_empty() {
            format!("@{n}")
        } else {
            format!("@{n}/{sub}")
        };
        Ok((r.path.join(&sub), lib))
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
        if !root_name_ok(name) {
            return Err("name: 1–32 letters, digits, - or _".into());
        }
        if !path.is_absolute() || !path.is_dir() {
            return Err(format!("{}: not a folder (a full path)", path.display()));
        }
        if path.starts_with(&self.dir) || self.dir.starts_with(path) {
            return Err("an indexed folder can't hold the library or be inside it".into());
        }
        self.roots.insert(
            name.to_owned(),
            Root {
                path: path.to_owned(),
                ..Default::default()
            },
        );
        Ok(())
    }

    /// Stops indexing folder `name`: its items leave the catalog (their files untouched).
    pub fn remove_root(&mut self, name: &str) -> Result<(), String> {
        self.roots.remove(name).ok_or("no such indexed folder")?;
        self.shares.borrow_mut().remove(name);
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

    /// Deletes item `id` (by `by`) into the trash: refused while anyone holds it in use
    /// (named in the error; [`delete_in_use`](Self::delete_in_use) overrides that).
    pub fn delete(&mut self, id: &str, by: &str) -> Result<(), String> {
        let id = &self.resolve(id).to_owned();
        let holders = self.holders(id);
        if !holders.is_empty() {
            return Err(format!(
                "in use by {} (deleting it anyway needs its name typed back)",
                holders.join(", ")
            ));
        }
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
        let id = &self.resolve(id).to_owned();
        let e = self.items.get(id).ok_or("no such item")?;
        let name = e.path.rsplit('/').next().unwrap_or(&e.path);
        let typed = confirm.trim();
        if typed.is_empty() || (typed != name && typed != id) {
            return Err(format!(
                "to delete an item in use, type its name ({name}) or id back"
            ));
        }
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

    pub(crate) fn move_to_trash(
        &mut self,
        id: &str,
        by: &str,
        kind: &'static str,
    ) -> Result<(), String> {
        let e = self.items.get(id).cloned().ok_or("no such item")?;
        protected_refusal(&e)?;
        if !self.may_write(&e.path) {
            return Err(READ_ONLY_SHARE.to_owned() + ": delete it there");
        }
        self.not_growing(&e)?;
        // An archived item has no file here: its object stays in the bucket for the
        // trash's days, then goes ([`crate::archive`]). An archived recording's folder
        // (its small files), if it is still there, goes into the trash as any recording's.
        let folder_here =
            e.kind == crate::recording::KIND && self.full(&e.path).is_some_and(|d| d.is_dir());
        if e.archived.is_none() || folder_here {
            let into = self.trash_dir_of(&e.path).join(id);
            std::fs::create_dir_all(&into).map_err(|x| x.to_string())?;
            let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
            let from = self.full(&e.path).ok_or("no such folder")?;
            crate::merge::move_file(&from, &into.join(name)).map_err(|x| x.to_string())?;
        }
        self.take(id);
        self.trash.insert(
            id.to_owned(),
            Trashed {
                entry: e,
                at: idn_common::epoch::secs(),
                by: by.to_owned(),
                merged: None,
            },
        );
        self.note(kind, id);
        Ok(())
    }

    /// Keeps `was` (an item's or set's JSON as kept) as the version an overwrite of `of`
    /// by `by` replaced: its id.
    pub(crate) fn keep_replaced(&mut self, what: &str, of: &str, was: Value, by: &str) -> String {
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
            }
            _ => self.put_back(&t)?,
        };
        let mut e = t.entry;
        e.path = path;
        self.trash.remove(id);
        self.put(e.clone());
        self.note("added", id);
        crate::filekinds::after_restore(self, id, t.at, &t.by);
        Ok(e)
    }

    /// Trash older than [`trash_days`](Self::trash_days) removed for good.
    pub fn purge_trash(&mut self) {
        let old = idn_common::epoch::secs().saturating_sub(self.trash_days() * 86_400);
        // (An archived item's object is deleted from the bucket first, then it leaves
        // the trash: [`crate::archive`].)
        let ids: Vec<(String, PathBuf)> = self
            .trash
            .iter()
            .filter(|(_, t)| t.at < old && t.entry.archived.is_none())
            .map(|(id, t)| (id.clone(), self.trashed_at(&t.entry.path, id)))
            .collect();
        for (id, dir) in ids {
            let _ = std::fs::remove_dir_all(dir);
            self.trash.remove(&id);
        }
        // (An item's bytes kept as a version go with it.)
        let files: Vec<String> = self
            .replaced
            .values()
            .filter(|r| r.at < old && r.file())
            .map(|r| r.id.clone())
            .collect();
        for id in files {
            self.drop_version_file(&id);
        }
        self.replaced.retain(|_, r| r.at >= old);
    }

    /// The archived items in the trash longer than its days: (id, where its bytes are),
    /// for their objects to be deleted ([`crate::archive`]).
    pub(crate) fn archived_trash_due(&self) -> Vec<(String, Archived)> {
        let old = idn_common::epoch::secs().saturating_sub(self.trash_days() * 86_400);
        self.trash
            .iter()
            .filter(|(_, t)| t.at < old)
            .filter_map(|(id, t)| Some((id.clone(), t.entry.archived.clone()?)))
            .collect()
    }

    /// Whether an item but `id`, here, in the trash or kept aside, is archived under `key`.
    /// (Kept aside: an archived recording of a copy, until its small files are here. Its
    /// sound could be deleted with the trash's entry of it during a long restore.)
    pub(crate) fn holds_object(&self, key: &str, id: &str) -> bool {
        self.items
            .values()
            .chain(self.trash.values().map(|t| &t.entry))
            .chain(self.gone.iter().map(|(e, ..)| e))
            .any(|e| e.id != id && e.archived.as_ref().is_some_and(|a| a.key == key))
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
        let u = Unneeded { key, place };
        self.unneeded.insert(u.name(), u);
    }

    /// The objects noted while the library had no archive set are in `place`. Whether there
    /// were any.
    pub(crate) fn place_unneeded(&mut self, place: &ObjectPlace) -> bool {
        let (none, placed): (Vec<_>, Vec<_>) = std::mem::take(&mut self.unneeded)
            .into_values()
            .partition(|u| u.place.is_none());
        self.unneeded = placed.into_iter().map(|u| (u.name(), u)).collect();
        let any = !none.is_empty();
        for u in none {
            self.note_unneeded(u.key, Some(place.clone()));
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
        if from.exists()
            && let Err(e) = std::fs::rename(&from, from.with_file_name(&new))
        {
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
