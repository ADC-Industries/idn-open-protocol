//! Whether the disk a place for recordings is on is there. A disk unmounted (or mounted
//! late) leaves its empty mount point: whatever is written there lies on the system's
//! disk, hidden once the right one is back. The library knows its own folder
//! ([`library_there`]); of any other, where its disk was mounted says it ([`FolderSeen`]).

use crate::META_DIR;
use idn_common::code::{Code, FOLDER_AWAY, LIBRARY_AWAY};
use idn_common::fsutil::{Saved, is_mount_point, read_saved, write_atomic};
use idn_common::log::{file_trouble, log};
use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// The file a program keeps its [`FolderSeen`] in, in the folder of its settings. (Not named
/// as a setting, `.json`: the daily settings copies are for any machine, and this is about
/// the disks of this one.)
pub const DISKS_FILE: &str = "recording-disks";

/// Refused ([`LIBRARY_AWAY`], `busy`) unless a library is in the folder `library`: one that
/// was opened there at any time has its own hidden folder in it, an empty mount point none.
/// For who writes beside the library, not through it.
pub fn library_there(library: &Path) -> io::Result<()> {
    if library.join(META_DIR).is_dir() {
        return Ok(());
    }
    Err(Code::Busy.io(LIBRARY_AWAY))
}

/// Where the disk of each recordings folder outside a library was mounted when the folder
/// was last looked at, kept in a file for the next start: a disk that is away then already
/// is known to be. (Not known: the disk of a folder never looked at while it was there.)
#[derive(Debug, Default)]
pub struct FolderSeen {
    /// The folders on a disk mounted below the system's own, each with its mount point.
    disks: Mutex<BTreeMap<PathBuf, PathBuf>>,
    /// Where they are kept (`None`: in memory only).
    file: Option<PathBuf>,
    /// One save at a time.
    saving: Mutex<()>,
    /// The file couldn't be read at the last look: it isn't written over.
    unread: AtomicBool,
    /// What is in memory isn't in the file yet: tried again at the next look.
    unsaved: AtomicBool,
}

/// A folder as it is now.
#[derive(Default)]
struct Now {
    /// It is there.
    there: bool,
    /// Something not hidden is in it.
    holds: bool,
    /// The mount point of the disk it is on (`None`: the system's own, or not told).
    mount: Option<PathBuf>,
    /// No folder above it is there either, not even its drive or share.
    no_drive: bool,
}

/// What a look at a folder says.
#[derive(Debug, PartialEq)]
enum Told {
    /// Its disk isn't there.
    Away,
    /// It is on the disk mounted here.
    On(PathBuf),
    /// It is on the system's own disk, or taken as it is.
    Here,
    /// Nothing new: a folder not made yet.
    Same,
}

impl Now {
    /// `noted`: where its disk was mounted when last seen, and whether one is there now.
    fn told(self, noted: Option<(&Path, bool)>) -> Told {
        // (Something in the folder without its disk: a person goes on without it.)
        let gone = noted.is_some_and(|(_, mounted)| !mounted) && !self.holds;
        // (Asked before the mount it is on now: that is the disk the missing one was
        // mounted on, which may itself be another than the system's.)
        if gone || self.no_drive {
            return Told::Away;
        }
        match self.mount {
            Some(m) => Told::On(m),
            None if self.there => Told::Here,
            None => Told::Same,
        }
    }
}

impl FolderSeen {
    /// Kept in `file` ([`DISKS_FILE`]) from one start to the next.
    pub fn kept_in(file: PathBuf) -> FolderSeen {
        FolderSeen {
            file: Some(file),
            ..FolderSeen::default()
        }
    }

    /// Looks at `dir`: refused (`busy`, [`FOLDER_AWAY`]) when nothing is mounted now where
    /// its disk was at the last look, and nothing is in it; or when not even its drive is
    /// there. What it learned is in the file then.
    pub fn check(&self, dir: &Path) -> io::Result<()> {
        let seen = self.look_at(dir);
        self.save_due();
        seen
    }

    /// [`FolderSeen::check`], what it learned not saved yet ([`FolderSeen::save_due`]): the
    /// disk of `dir` answered, the one the file is on may not.
    pub fn look_at(&self, dir: &Path) -> io::Result<()> {
        let mut noted = self.noted(dir);
        // (Tried again while the file can't be read: it isn't saved until it is.)
        if (noted.is_none() || self.unread.load(Ordering::Relaxed)) && self.load() {
            noted = self.noted(dir);
        }
        // (The disk asked with nothing locked.)
        let noted = noted.map(|m| {
            let mounted = is_mount_point(&m);
            (m, mounted)
        });
        match look(dir).told(noted.as_ref().map(|(m, on)| (m.as_path(), *on))) {
            Told::Away => {
                let at = noted.map(|(m, _)| m);
                let at = at.or_else(|| dir.ancestors().last().map(Path::to_owned));
                return Err(Code::Busy.io(format!(
                    "busy: the folder {}, on the disk at {}: {FOLDER_AWAY}",
                    dir.display(),
                    at.unwrap_or_default().display()
                )));
            }
            Told::On(mount) => {
                let was = self.disks.lock_ok().insert(dir.to_owned(), mount.clone());
                if was.is_none_or(|w| w != mount) {
                    self.unsaved.store(true, Ordering::Relaxed);
                }
            }
            Told::Here => {
                let was = self.disks.lock_ok().remove(dir);
                if let Some(mount) = was {
                    log(&format!(
                        "the folder {} is no longer on the disk at {}: it is used as it is now",
                        dir.display(),
                        mount.display()
                    ));
                    self.unsaved.store(true, Ordering::Relaxed);
                }
            }
            Told::Same => {}
        }
        Ok(())
    }

    /// Whether something learned isn't in the file yet.
    pub fn is_unsaved(&self) -> bool {
        self.file.is_some() && self.unsaved.load(Ordering::Relaxed)
    }

    /// Saves what the last looks learned, if they learned anything. Not waited for while
    /// another thread saves: that one sees to it.
    pub fn save_due(&self) {
        while self.is_unsaved() && self.save() {}
    }

    fn noted(&self, dir: &Path) -> Option<PathBuf> {
        self.disks.lock_ok().get(dir).cloned()
    }

    /// The folders of the file not known here yet taken from it: whether it had any.
    fn load(&self) -> bool {
        let Some(file) = &self.file else {
            return false;
        };
        let parse = |b: &[u8]| serde_json::from_slice::<BTreeMap<PathBuf, PathBuf>>(b).ok();
        let (read, trouble) = match read_saved(file, parse) {
            Saved::Read(all) => (all, None),
            Saved::Damaged(why) => {
                log(&why);
                (None, None)
            }
            Saved::Unread(why) => (None, Some(why)),
        };
        self.unread.store(trouble.is_some(), Ordering::Relaxed);
        if file_trouble(file, trouble.as_deref()) {
            log(&trouble.unwrap_or_default());
        }
        let Some(all) = read else {
            return false;
        };
        let mut disks = self.disks.lock_ok();
        for (dir, mount) in all {
            disks.entry(dir).or_insert(mount);
        }
        true
    }

    /// The folders into the file: whether they are; what can't be written now is tried again
    /// at the next look.
    fn save(&self) -> bool {
        let Some(file) = &self.file else {
            return false;
        };
        // (Its disk may hang: one thread waits for it, not every look at another disk.)
        let Some(_one) = self.saving.try_lock_ok() else {
            return false;
        };
        // (The settings' folder is made by who keeps settings in it, not here.)
        if self.unread.load(Ordering::Relaxed) || !file.parent().is_some_and(Path::is_dir) {
            return false;
        }
        // (Before the folders are read: one changed meanwhile is saved at the next look.)
        self.unsaved.store(false, Ordering::Relaxed);
        let data = {
            let disks = self.disks.lock_ok();
            // (A path that isn't Unicode is known until the program ends.)
            let all: BTreeMap<&str, &str> = disks
                .iter()
                .filter_map(|(dir, mount)| Some((dir.to_str()?, mount.to_str()?)))
                .collect();
            serde_json::to_vec_pretty(&all).unwrap_or_default()
        };
        let failed = write_atomic(file, &data).err().map(|e| {
            self.unsaved.store(true, Ordering::Relaxed);
            format!("{}: {e}", file.display())
        });
        let saved = failed.is_none();
        if file_trouble(file, failed.as_deref()) {
            log(&failed.unwrap_or_default());
        }
        saved
    }
}

fn look(dir: &Path) -> Now {
    let holds = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| !e.file_name().as_encoded_bytes().starts_with(b"."));
    Now {
        there: dir.is_dir(),
        holds,
        mount: mount_of(dir),
        no_drive: dir.is_absolute() && !dir.ancestors().any(Path::exists),
    }
}

/// The mount point of the disk `dir` is on: itself, or the nearest folder above it that is on
/// another disk than its parent. `None`: the system's own disk, `dir` not there, or not told.
fn mount_of(dir: &Path) -> Option<PathBuf> {
    // (Links followed. On Windows a disk mounted in a folder is named by its own path once
    // they are, and the folder it is mounted in no longer seen: the path as given.)
    let real = if cfg!(windows) {
        std::path::absolute(dir)
    } else {
        dir.canonicalize()
    };
    let real = real.ok()?;
    real.ancestors()
        .find(|p| is_mount_point(p))
        .map(Path::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::code::code_of;
    use idn_common::testing::TempDir;

    /// An empty folder where the library was is not the library; a new one with nothing in
    /// it yet is.
    #[test]
    fn an_empty_mount_point_is_no_library() {
        let dir = TempDir::new("library-there");
        let e = library_there(dir.path()).unwrap_err();
        assert_eq!(
            (code_of(&e), e.to_string()),
            (Code::Busy, LIBRARY_AWAY.into())
        );
        assert!(library_there(&dir.join("gone")).is_err());
        let e = crate::recording::can_record_in(dir.path()).unwrap_err();
        assert_eq!(code_of(&e), Code::Busy);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        std::fs::create_dir(dir.join(META_DIR)).unwrap();
        crate::recording::can_record_in(dir.path()).unwrap();
        assert!(dir.join(crate::recording::FOLDER).is_dir());
    }

    /// What a look says of a folder whose disk was mounted at `/mnt`: away while nothing is
    /// mounted there and nothing is in it, on whatever disk its empty mount point is.
    #[test]
    fn a_folder_whose_disk_went_is_told_from_an_empty_one() {
        let mnt = Path::new("/mnt");
        let on = |m: &str| Some(PathBuf::from(m));
        let now = |there, holds, mount| Now {
            there,
            holds,
            mount,
            no_drive: false,
        };
        // Nothing known of it.
        assert_eq!(now(true, false, None).told(None), Told::Here);
        assert_eq!(now(false, false, None).told(None), Told::Same);
        assert_eq!(
            now(true, false, on("/mnt")).told(None),
            Told::On(mnt.into())
        );
        // Its disk there, whatever is in it; the folder not made on it yet.
        let there = Some((mnt, true));
        assert_eq!(
            now(true, false, on("/mnt")).told(there),
            Told::On(mnt.into())
        );
        assert_eq!(now(false, false, None).told(there), Told::Same);
        // Its disk away: the folder gone, or its mount point empty, on the system's disk or
        // on another.
        let away = Some((mnt, false));
        assert_eq!(now(false, false, None).told(away), Told::Away);
        assert_eq!(now(true, false, None).told(away), Told::Away);
        assert_eq!(now(true, false, on("/")).told(away), Told::Away);
        // Something put in it: used without its disk.
        assert_eq!(now(true, true, None).told(away), Told::Here);
        assert_eq!(now(true, true, on("/")).told(away), Told::On("/".into()));
        // Its drive isn't there: nothing need be known of it.
        let none = Now {
            no_drive: true,
            ..Now::default()
        };
        assert_eq!(none.told(None), Told::Away);
    }

    /// A disk away since before the program started: known from the file, until something is
    /// put in the folder; then the file no longer says it.
    #[test]
    fn a_disk_away_at_the_start_is_known() {
        let dir = TempDir::new("folder-seen-kept");
        let (file, disk) = (dir.join(DISKS_FILE), dir.join("disk"));
        let takes = disk.join("takes");
        std::fs::create_dir_all(&takes).unwrap();
        // (As kept while a disk was mounted at `disk`, where none is.)
        let kept = serde_json::json!({takes.to_str().unwrap(): disk.to_str().unwrap()});
        std::fs::write(&file, kept.to_string()).unwrap();
        let seen = FolderSeen::kept_in(file.clone());
        for _ in 0..2 {
            let e = seen.check(&takes).unwrap_err();
            assert_eq!(code_of(&e), Code::Busy);
            assert!(e.to_string().contains(disk.to_str().unwrap()), "{e}");
            assert!(e.to_string().ends_with(FOLDER_AWAY), "{e}");
        }
        // Its folder gone with it.
        std::fs::remove_dir(&takes).unwrap();
        assert!(seen.check(&takes).is_err());
        std::fs::create_dir_all(takes.join("one")).unwrap();
        seen.check(&takes).unwrap();
        std::fs::remove_dir(takes.join("one")).unwrap();
        FolderSeen::kept_in(file).check(&takes).unwrap();
    }

    /// What is known of the other folders stays in the file, and one that can't be read
    /// isn't written over.
    #[test]
    fn the_file_keeps_the_other_folders() {
        let dir = TempDir::new("folder-seen-others");
        let file = dir.join(DISKS_FILE);
        let kept = br#"{"/elsewhere/takes": "/elsewhere"}"#;
        std::fs::write(&file, kept).unwrap();
        let seen = FolderSeen::kept_in(file.clone());
        assert!(seen.load());
        let other = (PathBuf::from("/b/takes"), PathBuf::from("/b"));
        seen.disks.lock_ok().insert(other.0, other.1);
        seen.unread.store(true, Ordering::Relaxed);
        seen.save();
        assert_eq!(std::fs::read(&file).unwrap(), kept);
        seen.unread.store(false, Ordering::Relaxed);
        seen.save();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let all = serde_json::json!({"/b/takes": "/b", "/elsewhere/takes": "/elsewhere"});
        assert_eq!(v, all);
    }

    /// While one thread waits for the disk the file is on, a look at a folder is answered, and
    /// what it learned is saved once the file can be written.
    #[test]
    fn a_file_that_hangs_holds_up_no_look() {
        let dir = TempDir::new("folder-seen-hangs");
        let (file, disk) = (dir.join(DISKS_FILE), dir.join("disk"));
        let takes = disk.join("takes");
        std::fs::create_dir_all(takes.join("one")).unwrap();
        let kept = serde_json::json!({takes.to_str().unwrap(): disk.to_str().unwrap()});
        std::fs::write(&file, kept.to_string()).unwrap();
        let seen = FolderSeen::kept_in(file.clone());
        let hangs = seen.saving.lock_ok();
        // (Something in it without its disk: no longer noted as on that.)
        seen.check(&takes).unwrap();
        assert!(seen.is_unsaved());
        assert_eq!(std::fs::read(&file).unwrap(), kept.to_string().as_bytes());
        drop(hangs);
        seen.check(&takes).unwrap();
        assert!(!seen.is_unsaved());
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_ne!(v[takes.to_str().unwrap()], disk.to_str().unwrap());
    }

    /// On the real file system: a folder on no mount of its own is never away.
    #[test]
    fn a_folder_emptied_is_there() {
        let dir = TempDir::new("folder-seen");
        let takes = dir.join("takes");
        std::fs::create_dir_all(takes.join("one")).unwrap();
        let seen = FolderSeen::default();
        seen.check(&takes).unwrap();
        std::fs::remove_dir(takes.join("one")).unwrap();
        seen.check(&takes).unwrap();
    }
}
