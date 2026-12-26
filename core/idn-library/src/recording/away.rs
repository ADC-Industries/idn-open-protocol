//! Whether the disk a place for recordings is on is there. A disk unmounted (or mounted
//! late) leaves its empty mount point: whatever is written there lies on the system's
//! disk, hidden once the right one is back. The library knows its own folder
//! ([`library_there`]); of any other, what it was at the last look says it ([`FolderSeen`]).

use crate::META_DIR;
use idn_common::code::{Code, FOLDER_AWAY, LIBRARY_AWAY};
use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Refused ([`LIBRARY_AWAY`], `busy`) unless a library is in the folder `library`: one that
/// was opened there at any time has its own hidden folder in it, an empty mount point none.
/// For who writes beside the library, not through it.
pub fn library_there(library: &Path) -> io::Result<()> {
    if library.join(META_DIR).is_dir() {
        return Ok(());
    }
    Err(Code::Busy.io(LIBRARY_AWAY))
}

/// The recordings folders outside a library as they were when last looked at, in memory
/// only: a folder whose disk was away already at the first look isn't known to be.
#[derive(Debug, Default)]
pub struct FolderSeen {
    /// The folders that held something, each with the device its disk's mount point is on.
    held: Mutex<BTreeMap<PathBuf, u64>>,
}

/// A folder as it is now.
struct Now {
    /// Something not hidden is in it.
    holds: bool,
    /// The file system it is on (not there: its nearest folder that is).
    on: Option<u64>,
    /// The file system its own is mounted on.
    under: Option<u64>,
}

impl FolderSeen {
    /// Looks at `dir`: refused (`busy`, [`FOLDER_AWAY`]) when it held something at the last
    /// look and is now empty or gone, on the file system its disk was mounted on.
    pub fn check(&self, dir: &Path) -> io::Result<()> {
        // (The disk asked with nothing locked.)
        let now = look(dir);
        self.compare(dir, &now)
    }

    fn compare(&self, dir: &Path, now: &Now) -> io::Result<()> {
        let mut held = self.held.lock_ok();
        if now.holds {
            match now.under {
                Some(under) => held.insert(dir.to_owned(), under),
                None => held.remove(dir),
            };
            return Ok(());
        }
        match held.get(dir).copied() {
            Some(under) if now.on == Some(under) => {
                Err(Code::Busy.io(format!("busy: the folder {}: {FOLDER_AWAY}", dir.display())))
            }
            // (Emptied on its own disk, or never held anything.)
            _ => {
                held.remove(dir);
                Ok(())
            }
        }
    }
}

fn look(dir: &Path) -> Now {
    let holds = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| !e.file_name().as_encoded_bytes().starts_with(b"."));
    let on = dir.ancestors().find_map(device);
    let under = dir.canonicalize().ok().and_then(|real| {
        let own = device(&real)?;
        real.ancestors()
            .skip(1)
            .filter_map(device)
            .find(|d| *d != own)
    });
    Now { holds, on, under }
}

/// The file system `p` is on.
#[cfg(unix)]
fn device(p: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(p).ok().map(|m| m.dev())
}

/// (Not asked here: no folder is taken for away.)
#[cfg(not(unix))]
fn device(_p: &Path) -> Option<u64> {
    None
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

    /// A folder that held recordings, empty or gone on the file system under its own: away
    /// until its disk is back. One emptied on its own disk isn't.
    #[test]
    fn a_folder_whose_disk_went_is_told_from_an_empty_one() {
        let seen = FolderSeen::default();
        let dir = Path::new("/mnt/takes");
        let look = |holds, on, under| {
            let now = Now {
                holds,
                on: Some(on),
                under,
            };
            seen.compare(dir, &now)
        };
        // Empty at the first look: nothing is known of it.
        look(false, 1, None).unwrap();
        look(true, 7, Some(1)).unwrap();
        for _ in 0..2 {
            let e = look(false, 1, None).unwrap_err();
            assert_eq!(code_of(&e), Code::Busy);
            assert!(e.to_string().contains("/mnt/takes"), "{e}");
            assert!(e.to_string().ends_with(FOLDER_AWAY), "{e}");
        }
        // Back, then emptied by hand; then unmounted: nothing was in it.
        look(true, 7, Some(1)).unwrap();
        look(false, 7, Some(1)).unwrap();
        look(false, 1, None).unwrap();
        // On the disk of the folders above it: never away.
        look(true, 1, None).unwrap();
        look(false, 1, None).unwrap();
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
