//! Copies to another disk made with the library's index let go.
//!
//! Between the library's own disk and an indexed folder's, a move is a copy, and a big file's
//! takes minutes. Made as part of the change, with the index held, every request waited for it.
//! So a change says first what it would copy ([`Index::to_delete`] and the others), nothing if
//! it would be refused; that is copied beside where it goes, under a hidden name, with the
//! index let go ([`LibraryServer::copied`]); then the change is made with the index held
//! ([`Index::with_copies`]): it checks everything again, and a copy whose original is still as
//! it was when it was begun is only renamed. One that isn't (written to, or moved, meanwhile)
//! is dropped, and copied again as part of the change.

use crate::META_DIR;
use crate::index::{Entry, Index, Trashed};
use crate::merge::{self, Rev};
use crate::server::{INCOMING_DIR, LibraryServer};
use idn_common::sync::LockOk as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

/// A file or folder to be copied to another disk before the change that moves it there.
#[derive(Debug)]
pub(crate) struct ToCopy {
    from: PathBuf,
    /// The copy's hidden name, on the disk it goes to.
    to: PathBuf,
    /// It goes into the library's trash: only while there is room ([`merge::room_in_trash`]).
    trash: bool,
}

/// A file's size and time, or those of every file in a folder, by path in it.
type Look = Vec<(PathBuf, u64, Option<SystemTime>)>;

/// What was copied, or why it couldn't be; a copy not used goes with it.
#[derive(Debug)]
pub(crate) struct Copied {
    from: PathBuf,
    at: PathBuf,
    /// The original as it was before the copy was begun.
    made: io::Result<Look>,
}

impl Drop for Copied {
    fn drop(&mut self) {
        // (None: taken by what goes on with it.)
        if !self.at.as_os_str().is_empty() {
            let _ = remove_copy(&self.at);
        }
    }
}

/// The copy at `at`, a file or a folder, removed.
fn remove_copy(at: &Path) -> io::Result<()> {
    std::fs::remove_file(at).or_else(|_| std::fs::remove_dir_all(at))
}

fn look_at(path: &Path) -> io::Result<Look> {
    fn walk(top: &Path, dir: &Path, out: &mut Look) -> io::Result<()> {
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let (path, m) = (e.path(), e.metadata()?);
            if m.is_dir() {
                walk(top, &path, out)?;
            } else {
                let rel = path.strip_prefix(top).unwrap_or(&path).to_owned();
                out.push((rel, m.len(), m.modified().ok()));
            }
        }
        Ok(())
    }
    let mut out = Look::new();
    if std::fs::symlink_metadata(path)?.is_dir() {
        walk(path, path, &mut out)?;
        out.sort();
    } else {
        let m = std::fs::metadata(path)?;
        out.push((PathBuf::new(), m.len(), m.modified().ok()));
    }
    Ok(out)
}

impl ToCopy {
    /// `from` to be put into the folder `into`, if that is on another disk.
    fn into_folder(ix: &Index, from: PathBuf, into: &Path) -> Option<ToCopy> {
        ix.other_disk(&from, into).then(|| ToCopy {
            from,
            to: merge::beside(&into.join("copy")),
            trash: false,
        })
    }

    fn copy(&self, stop: &AtomicBool) -> io::Result<Look> {
        if let Some(d) = self.to.parent() {
            std::fs::create_dir_all(d)?;
        }
        if self.trash {
            merge::room_in_trash(&self.from, &self.to)?;
        }
        let look = look_at(&self.from)?;
        if std::fs::symlink_metadata(&self.from)?.is_dir() {
            merge::copy_dir(&self.from, &self.to, stop)?;
        } else {
            let at = look.first().and_then(|(_, _, at)| *at);
            merge::copy_bytes(&self.from, &self.to, at, stop)?;
        }
        Ok(look)
    }
}

impl LibraryServer {
    /// What `plan` finds in the index copied, with the index let go.
    pub(crate) fn copied(&self, plan: impl FnOnce(&Index) -> Vec<ToCopy>) -> Vec<Copied> {
        let want = plan(&self.index.lock_ok());
        want.into_iter()
            .map(|w| {
                let made = w.copy(&self.work.stop);
                Copied {
                    from: w.from,
                    at: w.to,
                    made,
                }
            })
            .collect()
    }
}

impl Index {
    /// `change`, with `copies` made for it.
    pub(crate) fn with_copies<T>(
        &mut self,
        copies: Vec<Copied>,
        change: impl FnOnce(&mut Index) -> T,
    ) -> T {
        *self.copies.borrow_mut() = copies;
        let r = change(self);
        let left = std::mem::take(&mut *self.copies.borrow_mut());
        for c in left {
            self.let_go_of_made(&c.taken());
        }
        r
    }

    /// [`merge::move_file_until`], with the copy made ahead if there is one.
    pub(crate) fn move_file(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.put_copy(from, to).unwrap_or_else(|| {
            let (f, t, stop) = (from.to_owned(), to.to_owned(), self.stop.clone());
            self.reached(&[from, to], move || merge::move_file_until(&f, &t, &stop))
        })
    }

    /// [`merge::move_to_trash_dir`], with the copy made ahead if there is one.
    pub(crate) fn move_to_trash_dir(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.put_copy(from, to).unwrap_or_else(|| {
            let (f, t, stop) = (from.to_owned(), to.to_owned(), self.stop.clone());
            self.reached(&[from, to], move || merge::move_to_trash_dir(&f, &t, &stop))
        })
    }

    /// The copy at `at`, not used, removed if it can be now. (On a share that doesn't answer it
    /// goes at a later look, as one a stop left: [`merge::left_copy`].)
    fn let_go_of_made(&self, at: &Path) {
        let p = at.to_owned();
        let _ = self.reached(&[at], move || remove_copy(&p));
    }

    /// The copy of `from` made ahead, if `from` is still as it was then; the error, when it
    /// couldn't be made.
    pub(crate) fn copy_of(&self, from: &Path) -> Option<io::Result<Copied>> {
        let c = {
            let mut copies = self.copies.borrow_mut();
            let i = copies.iter().position(|c| c.from == from)?;
            copies.swap_remove(i)
        };
        let same = match &c.made {
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
            Ok(was) => {
                let (was, f) = (was.clone(), from.to_owned());
                self.reached(&[from], move || Ok(look_at(&f).is_ok_and(|now| now == was)))
            }
        };
        if let Ok(true) = same {
            return Some(Ok(c));
        }
        // (Not left to its drop: that would wait for a share with the index held.)
        self.let_go_of_made(&c.taken());
        same.err().map(Err)
    }

    /// The copy of `from` made ahead put at `to`, and `from` removed. `None`: none to use.
    fn put_copy(&self, from: &Path, to: &Path) -> Option<io::Result<()>> {
        let made = match self.copy_of(from)? {
            Ok(c) => c.taken(),
            Err(e) => return Some(Err(e)),
        };
        let (m, f, t) = (made.clone(), from.to_owned(), to.to_owned());
        let put = self.reached(&[from, to, &made], move || {
            if merge::put_in_place(&m, &t).is_err() {
                return Ok(false);
            }
            merge::remove_moved(&f, &t).map(|()| true)
        });
        if !matches!(put, Ok(true)) {
            self.let_go_of_made(&made);
        }
        match put {
            Ok(true) => Some(Ok(())),
            Ok(false) => None,
            Err(e) => Some(Err(e)),
        }
    }

    /// What deleting item `id` made against `seen`, with `confirm` typed, would copy into the
    /// trash: its file, and those of the items attached to it.
    pub(crate) fn to_delete(&self, id: &str, confirm: Option<&str>, seen: Rev) -> Vec<ToCopy> {
        let ok = self.get(id).is_some_and(|e| seen.ok(e.rev))
            && self.may_delete(id, confirm).is_ok()
            && self.may_trash(self.resolve(id)).is_ok();
        if ok { self.to_trash(id) } else { Vec::new() }
    }

    /// What moving item `id`, and those attached to it, into the trash would copy.
    pub(crate) fn to_trash(&self, id: &str) -> Vec<ToCopy> {
        let id = self.resolve(id).to_owned();
        let attached = self.attachments_of(&id).into_iter().map(|(a, _)| a);
        std::iter::once(id.clone())
            .chain(attached)
            .filter_map(|i| self.one_to_trash(self.items.get(&i)?))
            .collect()
    }

    /// (A share whose index is on it has a trash of its own, on the same disk.)
    fn one_to_trash(&self, e: &Entry) -> Option<ToCopy> {
        let into = self.trash_dir_of(&e.path);
        if !self.may_write(&e.path) || !into.starts_with(&self.dir) {
            return None;
        }
        let from = self.full(&e.path)?;
        // (Beside the uploads coming in, on the trash's disk: what a stop leaves there goes
        // at the next open.)
        let incoming = self.dir.join(META_DIR).join(INCOMING_DIR);
        self.other_disk(&from, &into).then(|| ToCopy {
            from,
            to: merge::beside(&incoming.join("trash")),
            trash: true,
        })
    }

    /// What moving item `id` into library folder `folder` ([`Index::move_to`]) would copy.
    pub(crate) fn to_move(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
        seen: Rev,
    ) -> Vec<ToCopy> {
        let Ok(Some((e, into, ..))) = self.may_move(id, folder, confirm) else {
            return Vec::new();
        };
        self.full(&e.path)
            .filter(|_| seen.ok(e.rev))
            .and_then(|from| ToCopy::into_folder(self, from, &into))
            .into_iter()
            .collect()
    }

    /// What merging `drop` into item `keep` ([`Index::merge`]) would copy: the files of those
    /// that would be merged, and of their attachments `keep` has too.
    pub(crate) fn to_merge(
        &self,
        keep: &str,
        drop: &[String],
        holder: Option<&str>,
        confirm: bool,
    ) -> Vec<ToCopy> {
        let keep = self.resolve(keep);
        let mut out = Vec::new();
        for d in drop {
            if self.merge_refusal(keep, d, holder, confirm).is_some() {
                continue;
            }
            let twins = self.attachments_of(d).into_iter();
            let twins = twins.filter(|(a, role)| self.twin_attachment(keep, a, role).is_some());
            for i in std::iter::once(d.clone()).chain(twins.map(|(a, _)| a)) {
                out.extend(self.items.get(&i).and_then(|e| self.one_to_trash(e)));
            }
        }
        out
    }

    /// What putting item `id` back from the trash as `how` ([`Index::restore_as`]) would copy:
    /// its file, and those of the items that come back with it.
    pub(crate) fn to_restore(&self, id: &str, how: Option<&str>) -> Vec<ToCopy> {
        let Some(t) = self.trash.get(id) else {
            return Vec::new();
        };
        if t.merged.is_some() && how.is_none() {
            return Vec::new();
        }
        let with = self.trash.values().filter(|a| {
            t.merged.is_none()
                && a.entry.attached_to.as_deref() == Some(id)
                && crate::filekinds::went_together(a, t.at, &t.by)
        });
        let back = |t: &Trashed| {
            let name = merge::file_name(&t.entry.path);
            let from = self.trashed_at(&t.entry.path, &t.entry.id).join(name);
            let (into, _) = self.back_to(t).ok()?;
            ToCopy::into_folder(self, from, &into)
        };
        std::iter::once(t).chain(with).filter_map(back).collect()
    }

    /// What replacing item `id`'s file by the one at `new` ([`Index::replace_file`]) would
    /// copy: that file, and the one it has, kept in the trash. `sha`: `new`'s, if known.
    pub(crate) fn to_replace(
        &self,
        id: &str,
        new: &Path,
        sha: Option<&str>,
        seen: Rev,
    ) -> Vec<ToCopy> {
        let Some(e) = self.get(id).filter(|e| seen.ok(e.rev)) else {
            return Vec::new();
        };
        let same = !e.unsettled && sha.is_some() && e.sha256.as_deref() == sha;
        let Some(to) = self.full(&e.path) else {
            return Vec::new();
        };
        if same || self.may_replace(e).is_err() {
            return Vec::new();
        }
        let new = to
            .parent()
            .and_then(|into| ToCopy::into_folder(self, new.to_owned(), into));
        new.into_iter().chain(self.one_to_trash(e)).collect()
    }

    /// What putting the file at `file` into library folder `folder` would copy.
    pub(crate) fn to_add(&self, file: &Path, folder: &str) -> Vec<ToCopy> {
        let into = self.folder_place(folder).ok();
        into.and_then(|(into, _)| ToCopy::into_folder(self, file.to_owned(), &into))
            .into_iter()
            .collect()
    }
}

impl Copied {
    /// Where the copy is, for what goes on with it: it stays when this goes.
    pub(crate) fn taken(mut self) -> PathBuf {
        std::mem::take(&mut self.at)
    }

    /// Where the copy is.
    #[cfg(test)]
    pub(crate) fn at(&self) -> &Path {
        &self.at
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index;
    use idn_common::fsutil::other_disk;
    use idn_common::testing::{TempDir, skip};

    /// A folder on another disk than the tests' own, gone when dropped.
    struct Other(PathBuf);

    impl Drop for Other {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn other(than: &Path) -> Option<Other> {
        let o = Path::new("/dev/shm").join(format!("idn-copies-{}", index::new_id()));
        if std::fs::create_dir(&o).is_err() {
            skip("host", "no /dev/shm to make a second disk of");
            return None;
        }
        let o = Other(o);
        if !other_disk(&o.0, than) {
            skip("host", "the tests' folder is on /dev/shm itself");
            return None;
        }
        Some(o)
    }

    fn incoming(lib: &Path) -> usize {
        let dir = lib.join(META_DIR).join(INCOMING_DIR);
        std::fs::read_dir(dir).map_or(0, |d| d.count())
    }

    /// Items of an indexed folder on another disk deleted, put back, moved, given new bytes
    /// and merged: each file is where it belongs, whole, and no copy is left over.
    #[test]
    fn changes_across_disks_leave_whole_files_and_no_copies() {
        let base = TempDir::new("lib-copies");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        let Some(nas) = other(&dir) else { return };
        let nas = &nas.0;
        std::fs::write(nas.join("a.mp4"), b"aaaa").unwrap();
        std::fs::write(nas.join("b.mp4"), b"bbbb").unwrap();
        std::fs::write(nas.join("c.mp4"), b"cccc").unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        s.add_root("NAS", nas).unwrap();
        s.set_share("NAS", &serde_json::json!({"write": true}))
            .unwrap();
        let count = |d: &Path| {
            let all = std::fs::read_dir(d).unwrap().flatten();
            all.filter(|e| e.file_name() != META_DIR).count()
        };

        let a = s.id_of("@NAS/a.mp4").unwrap();
        s.delete(&a, "me", None).unwrap();
        let trashed = dir.join(META_DIR).join("trash").join(&a).join("a.mp4");
        assert_eq!(std::fs::read(&trashed).unwrap(), b"aaaa");
        assert!(!nas.join("a.mp4").exists());
        assert_eq!((incoming(&dir), count(nas)), (0, 2));

        assert_eq!(s.restore(&a).unwrap().path, "@NAS/a.mp4");
        assert_eq!(std::fs::read(nas.join("a.mp4")).unwrap(), b"aaaa");
        assert!(!trashed.exists());
        assert_eq!(count(nas), 3);

        let b = s.id_of("@NAS/b.mp4").unwrap();
        assert_eq!(s.move_item(&b, "In", None).unwrap().path, "In/b.mp4");
        assert_eq!(std::fs::read(dir.join("In/b.mp4")).unwrap(), b"bbbb");
        assert_eq!((count(nas), count(&dir.join("In"))), (2, 1));

        let new = base.join("new.mp4");
        std::fs::write(&new, b"new bytes").unwrap();
        s.replace_from(&a, &new, Rev::default(), "me").unwrap();
        assert_eq!(std::fs::read(nas.join("a.mp4")).unwrap(), b"new bytes");
        let v = s.index.lock_ok().replaced(Some(&a))[0].id.clone();
        let kept = dir.join(META_DIR).join("trash").join(v).join("a.mp4");
        assert_eq!(std::fs::read(kept).unwrap(), b"aaaa");
        assert_eq!((incoming(&dir), count(nas)), (0, 2));

        // (Refused: nothing copied for it.)
        let c = s.id_of("@NAS/c.mp4").unwrap();
        s.marks("show", "add", std::slice::from_ref(&c)).unwrap();
        let none = |ix: &Index| ix.to_delete(&c, None, Rev::default()).is_empty();
        assert!(none(&s.index.lock_ok()));
        assert!(s.delete(&c, "me", None).is_err());
        assert_eq!((incoming(&dir), count(nas)), (0, 2));
    }

    /// A copy made ahead is what goes into the trash; one whose original was written to
    /// since isn't, and the bytes of now are kept.
    #[test]
    fn a_copy_is_used_only_while_its_original_is_as_it_was() {
        let base = TempDir::new("lib-copies-stale");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        let Some(nas) = other(&dir) else { return };
        let nas = &nas.0;
        std::fs::write(nas.join("a.mp4"), b"aaaa").unwrap();
        std::fs::write(nas.join("b.mp4"), b"bbbb").unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        s.add_root("NAS", nas).unwrap();
        s.set_share("NAS", &serde_json::json!({"write": true}))
            .unwrap();
        for (name, changed, want) in [
            ("a.mp4", None, &b"marked"[..]),
            ("b.mp4", Some(b"longer now"), &b"longer now"[..]),
        ] {
            let id = s.id_of(&format!("@NAS/{name}")).unwrap();
            let copies = s.copied(|ix| ix.to_delete(&id, None, Rev::default()));
            assert_eq!((copies.len(), incoming(&dir)), (1, 1));
            // (Told from the original by other bytes.)
            std::fs::write(copies[0].at(), b"marked").unwrap();
            if let Some(b) = changed {
                std::fs::write(nas.join(name), b).unwrap();
            }
            let mut ix = s.index.lock_ok();
            ix.with_copies(copies, |ix| ix.delete(&id, "me")).unwrap();
            let trashed = dir.join(META_DIR).join("trash").join(&id).join(name);
            assert_eq!(std::fs::read(trashed).unwrap(), want);
            assert!(!nas.join(name).exists());
            assert_eq!(incoming(&dir), 0);
        }
    }
}
