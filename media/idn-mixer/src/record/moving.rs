//! A finished recording's folder moved between its places (§M.34): renamed when both are
//! on one file system, else copied into a hidden folder beside its new place, checked file
//! by file, given its name there, and only then the old one deleted. A move cut short (a
//! crash, a power cut) leaves the recording whole where it was and a hidden folder no
//! list shows: taken away when the recording is moved again, or as a desk
//! starts. While it is copied the hidden folder is marked growing, so a backup passes
//! over it.

use idn_common::fsutil::{copied_instead, sync_folder_of};
use idn_library::recording::{DEPTH_MAX, STALE, touched_within};
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// The hidden folder a recording is copied into is named so, then its name.
const ARRIVING: &str = ".moving-";
/// The hidden name a recording's folder has while it is deleted.
const LEAVING: &str = ".deleting-";
/// Held (an advisory lock) in the hidden folder by the desk that copies into it: a desk
/// that stopped holds none.
const HOLD: &str = "moving.lock";

/// `dir`'s hidden name, `prefix` before its own.
fn hidden(dir: &Path, prefix: &str) -> PathBuf {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    dir.with_file_name(format!("{prefix}{name}"))
}

/// Moves the recording in `from` to `to` (which must not exist; its parent is made). Refused
/// when a copy would leave less than `keep` bytes free on the new place's disk. A rename
/// refused on one disk is the answer, with nothing changed.
pub fn move_dir(from: &Path, to: &Path, keep: u64) -> io::Result<()> {
    if to.exists() {
        return Err(taken(to));
    }
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p)?;
    }
    match std::fs::rename(from, to) {
        Ok(()) => {
            sync_folder_of(to);
            return Ok(());
        }
        Err(e) if !copied_instead(&e, from, to) => return Err(e),
        Err(_) => {}
    }
    if let Some(p) = to.parent() {
        let files = idn_library::recording::files(from);
        let size: u64 = files.iter().map(|(_, n)| n).sum();
        room(p, size.saturating_add(keep))?;
    }
    let arriving = Arriving::take(to)?;
    let dir = arriving.dir.clone();
    let copied = match copy_checked(from, &dir) {
        Ok(()) => arriving.place(to),
        Err(e) => {
            drop(arriving);
            Err(e)
        }
    };
    if let Err(e) = copied {
        // (Only what this move made: never a folder that came to be at `to`.)
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    delete_dir(from).map_err(|e| {
        idn_common::err::other(format_args!(
            "copied to {}, but {} couldn't be removed: {e}",
            to.display(),
            from.display()
        ))
    })
}

/// Refused when the disk that holds the folder `at` plainly has no room for `needed` bytes
/// (known at once, and not after hours of writing). A disk that doesn't say is taken to
/// have it.
pub(crate) fn room(at: &Path, needed: u64) -> io::Result<()> {
    match idn_open_protocol::diag::short_of_room(at, needed, 0) {
        Some(free) => Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "not enough room in {}: {} MB needed at least, {} MB free",
                at.display(),
                needed.div_ceil(1_000_000),
                free / 1_000_000
            ),
        )),
        None => Ok(()),
    }
}

/// Deletes the recording's folder `dir`: out of every list at once (one rename), then
/// removed, so one half deleted is never taken for a recording. What an earlier one of its
/// name left and can't be removed is passed by: this one gets a hidden name of its own.
pub(crate) fn delete_dir(dir: &Path) -> io::Result<()> {
    let first = hidden(dir, LEAVING);
    let mut gone = first.clone();
    let mut k = 2;
    while gone.symlink_metadata().is_ok() && std::fs::remove_dir_all(&gone).is_err() {
        gone = first.with_file_name(format!(
            "{} ({k})",
            first.file_name().unwrap_or_default().to_string_lossy()
        ));
        k += 1;
    }
    std::fs::rename(dir, &gone)?;
    match std::fs::remove_dir_all(&gone) {
        // (Cleared meanwhile, as what was left: [`clear_left`].)
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(idn_common::err::other(format_args!(
            "out of the recordings, but not all of it could be removed (tried again when \
                 a desk starts; it is in {}): {e}",
            gone.display()
        ))),
        _ => Ok(()),
    }
}

fn taken(to: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{} is there already", to.display()),
    )
}

/// The hidden folder a recording is copied into, held by this desk until it is dropped.
struct Arriving {
    dir: PathBuf,
    hold: File,
}

impl Arriving {
    /// The one for a recording to be at `to`, made empty: one a stopped desk left there
    /// taken away first, one another desk copies into now refused.
    fn take(to: &Path) -> io::Result<Arriving> {
        let dir = hidden(to, ARRIVING);
        if dir.is_dir() {
            if held(&dir) {
                return Err(idn_common::err::other(format_args!(
                    "another desk is moving it there now ({})",
                    dir.display()
                )));
            }
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir(&dir)?;
        let hold = File::create(dir.join(HOLD))?;
        // (A file system without locks: known in use by how lately it changed.)
        let _ = hold.try_lock();
        Ok(Arriving { dir, hold })
    }

    /// The copy in it, complete, given its place `to`: it is there whole or not at all.
    fn place(self, to: &Path) -> io::Result<()> {
        let Arriving { dir, hold } = self;
        drop(hold);
        std::fs::remove_file(dir.join(HOLD))?;
        idn_library::recording::clear_growing(&dir)?;
        if to.exists() {
            return Err(taken(to));
        }
        std::fs::rename(&dir, to)?;
        // (Not every share can sync a folder: an error here left the recording in both places.)
        sync_folder_of(to);
        Ok(())
    }
}

/// Whether a desk copies into the hidden folder `dir` now.
fn held(dir: &Path) -> bool {
    match File::open(dir.join(HOLD)).map(|f| f.try_lock()) {
        Ok(Ok(())) => false,
        Ok(Err(TryLockError::WouldBlock)) => true,
        // (Not held yet or no more, or a file system without locks: by its age.)
        _ => touched_within(dir, STALE, 2),
    }
}

/// What moves and deletions cut short left in the recordings' folder `root` taken away
/// (not what a desk copies into now): how many folders.
pub(crate) fn clear_left(root: &Path) -> usize {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with(LEAVING) || name.starts_with(ARRIVING) && !held(&e.path())
        })
        .filter(|e| std::fs::remove_dir_all(e.path()).is_ok())
        .count()
}

/// `from` copied whole into the folder `to` (there, empty but for its hold), marked
/// growing; each file's size checked.
fn copy_checked(from: &Path, to: &Path) -> io::Result<()> {
    idn_library::recording::mark_growing(to)?;
    let mut files = Vec::new();
    copy_tree(from, to, 0, &mut files)?;
    for (a, b) in &files {
        let (x, y) = (std::fs::metadata(a)?.len(), std::fs::metadata(b)?.len());
        if x != y {
            return Err(idn_common::err::other(format_args!(
                "{}: {y} bytes copied of {x}",
                b.display()
            )));
        }
    }
    // (Where it can be: not every share can sync a folder.)
    let _ = idn_common::fsutil::sync_dir(to);
    Ok(())
}

/// The files under `from` copied to `to` (each pair noted in `files`), folders made.
fn copy_tree(
    from: &Path,
    to: &Path,
    depth: usize,
    files: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    if depth > DEPTH_MAX {
        return Err(idn_common::err::invalid_data(format_args!(
            "{}: folders too deep",
            from.display()
        )));
    }
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (a, b) = (e.path(), to.join(e.file_name()));
        let kind = e.file_type()?;
        if kind.is_dir() {
            std::fs::create_dir(&b)?;
            copy_tree(&a, &b, depth + 1, files)?;
        } else if e.file_name() != idn_library::recording::LOCK {
            std::fs::copy(&a, &b)?;
            idn_common::fsutil::sync_file(&b)?;
            files.push((a, b));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recording `Take` in `root`, with a folder in it.
    fn take(root: &Path) -> PathBuf {
        let from = root.join("Take");
        std::fs::create_dir_all(from.join("sub")).unwrap();
        std::fs::write(from.join("session.json"), b"{}").unwrap();
        std::fs::write(from.join("01 Vox.wav"), vec![7u8; 1000]).unwrap();
        std::fs::write(from.join("sub").join("x.json"), b"{}").unwrap();
        from
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// Copied (as across file systems), every file the same size, the copy's growing mark
    /// and its hold gone; a name taken refused.
    #[test]
    fn copied_checked_then_removed() {
        let d = idn_common::testing::TempDir::new("mixer-move");
        let from = take(&d.join("a"));
        std::fs::create_dir_all(d.join("b")).unwrap();
        let to = d.join("b").join("Take");
        let arriving = Arriving::take(&to).unwrap();
        copy_checked(&from, &arriving.dir).unwrap();
        assert!(!to.exists(), "nothing in its place until it is whole");
        arriving.place(&to).unwrap();
        assert_eq!(names(&d.join("b")), ["Take"]);
        assert_eq!(names(&to), ["01 Vox.wav", "session.json", "sub"]);
        assert_eq!(std::fs::read(to.join("01 Vox.wav")).unwrap().len(), 1000);
        assert_eq!(std::fs::read(to.join("sub").join("x.json")).unwrap(), b"{}");
        std::fs::remove_dir_all(&to).unwrap();
        move_dir(&from, &to, 0).unwrap();
        assert!(!from.exists() && to.join("01 Vox.wav").is_file());
        std::fs::create_dir_all(&from).unwrap();
        assert!(move_dir(&to, &from, 0).is_err(), "the name is taken");
        assert!(to.is_dir(), "left where it was");
    }

    /// Refused only when the disk says it has less than is needed.
    #[test]
    fn room_is_refused_only_when_plainly_short() {
        let d = idn_common::testing::TempDir::new("mixer-move-room");
        assert!(room(&d, 0).is_ok());
        let e = room(&d, u64::MAX).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        assert!(e.to_string().contains("not enough room"), "{e}");
        assert!(room(&d.join("not there"), u64::MAX).is_ok(), "not known");
    }

    /// A copy cut short (its desk gone) is no recording in the new place: it is not
    /// listed, the recording is whole where it was, and moving it again works.
    #[test]
    fn a_move_cut_short_is_done_again() {
        let d = idn_common::testing::TempDir::new("mixer-move-cut");
        let from = take(&d.join("a"));
        std::fs::create_dir_all(d.join("b")).unwrap();
        let to = d.join("b").join("Take");
        let cut = Arriving::take(&to).unwrap();
        copy_checked(&from, &cut.dir).unwrap();
        std::fs::write(cut.dir.join("01 Vox.wav"), vec![7u8; 10]).unwrap();
        // Still being copied: another move there is refused, and it is not cleared.
        assert!(Arriving::take(&to).is_err());
        assert_eq!(clear_left(&d.join("b")), 0);
        // (The desk gone: its hold with it.)
        let left = cut.dir.clone();
        drop(cut);
        assert!(left.is_dir() && !to.exists());
        assert!(crate::record::recordings(&d.join("b")).is_empty());
        let again = Arriving::take(&to).unwrap();
        copy_checked(&from, &again.dir).unwrap();
        again.place(&to).unwrap();
        assert_eq!(std::fs::read(to.join("01 Vox.wav")).unwrap().len(), 1000);
        assert_eq!(names(&d.join("b")), ["Take"]);
    }

    /// A folder that came to be in the new place meanwhile is never touched.
    #[test]
    fn a_folder_come_meanwhile_is_left() {
        let d = idn_common::testing::TempDir::new("mixer-move-came");
        let from = take(&d.join("a"));
        std::fs::create_dir_all(d.join("b")).unwrap();
        let to = d.join("b").join("Take");
        let arriving = Arriving::take(&to).unwrap();
        copy_checked(&from, &arriving.dir).unwrap();
        std::fs::create_dir(&to).unwrap();
        assert!(arriving.place(&to).is_err());
        assert!(to.is_dir() && from.join("01 Vox.wav").is_file());
    }

    /// What an earlier deletion of a recording of that name left, and can't be removed, is
    /// no reason to refuse this one's.
    #[test]
    fn a_deletion_passes_by_what_an_earlier_one_left() {
        let d = idn_common::testing::TempDir::new("mixer-delete-left");
        let root = d.join("a");
        let from = take(&root);
        // (A file: no folder to remove.)
        std::fs::write(root.join(".deleting-Take"), b"x").unwrap();
        delete_dir(&from).unwrap();
        assert_eq!(names(&root), [".deleting-Take"]);
    }

    /// What moves and deletions cut short left is cleared; recordings are not.
    #[test]
    fn what_was_left_is_cleared() {
        let d = idn_common::testing::TempDir::new("mixer-move-left");
        let root = d.join("a");
        take(&root);
        drop(Arriving::take(&root.join("Other")).unwrap());
        std::fs::create_dir(root.join(".deleting-Old")).unwrap();
        std::fs::write(root.join(".deleting-Old").join("01.wav"), b"x").unwrap();
        assert_eq!(clear_left(&root), 2);
        assert_eq!(names(&root), ["Take"]);
        assert_eq!(clear_left(&d.join("nowhere")), 0);
    }
}
