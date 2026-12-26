//! What is known of the content of the files here without reading them whole again ([`Known`]):
//! only a store has an SHA-256 to compare a file with, and every file of the copy's size was
//! read whole for it, at the look and again at the restore (hours, for a large folder).

use super::Mode;
use super::plan::{Here, sha256_here};
use idn_common::sync::LockOk as _;
use idn_library::server::LibraryServer;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How long the SHA-256 of a file read here counts: from the look to the restore after it, and
/// for one run again after a stop.
const SUMS_KEPT: Duration = Duration::from_secs(24 * 3600);

/// A file that changed this short a time ago isn't kept: it may change again with the same time.
const JUST_CHANGED: Duration = Duration::from_secs(2);

/// The SHA-256 of a file here, as it was when it was read.
#[derive(Debug)]
struct Sum {
    size: u64,
    modified: SystemTime,
    sha256: String,
    read: Instant,
}

/// The SHA-256s of the files read here, by their paths, in memory only.
#[derive(Debug, Default)]
pub struct Sums(Mutex<HashMap<PathBuf, Sum>>);

/// How the files here are told by their content ([`Known::sha256`]).
#[derive(Clone, Default)]
pub struct Known {
    /// Those read before: kept from a look to the restore after it.
    pub sums: Arc<Sums>,
    /// The library whose folder it is: its index has the SHA-256 of what it read.
    pub library: Option<Arc<LibraryServer>>,
    /// Every file is read whole, whatever is known of it: this finds a file damaged on the
    /// disk with its size and time as they were.
    pub check_files: bool,
}

impl std::fmt::Debug for Known {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Known")
            .field("library", &self.library.is_some())
            .field("check_files", &self.check_files)
            .finish_non_exhaustive()
    }
}

impl Known {
    /// For a restore of `mode` (`None`: a look). One that puts the copy in place of what is
    /// here is to leave the folder as the copy is: it doesn't go by the index, read long ago
    /// perhaps, only by what was read for the look before it.
    pub(super) fn for_mode(&self, mode: Option<Mode>) -> Known {
        let mut known = self.clone();
        if mode == Some(Mode::Replace) {
            known.library = None;
        }
        known
    }

    /// Those read too long ago are forgotten.
    pub(super) fn forget_old(&self) {
        let mut sums = self.sums.0.lock_ok();
        sums.retain(|_, s| s.read.elapsed() < SUMS_KEPT);
    }

    /// The SHA-256 (hex) of the file at `at` here, found there as `h`: as it was read before,
    /// if its size and time are still the same, else read now. `stopped` ends it.
    pub(super) fn sha256(
        &self,
        at: &Path,
        h: &Here,
        stopped: &dyn Fn() -> bool,
    ) -> io::Result<String> {
        let is = |m: &std::fs::Metadata| m.modified().ok().map(|t| (m.len(), t));
        let before = std::fs::metadata(at).ok().as_ref().and_then(is);
        if !self.check_files
            && let Some((size, modified)) = before
        {
            if let Some(s) = self.sums.0.lock_ok().get(at)
                && (s.size, s.modified) == (size, modified)
                && s.read.elapsed() < SUMS_KEPT
            {
                return Ok(s.sha256.clone());
            }
            if size == h.size
                && let Some(l) = &self.library
                && let Some(sum) = l.sha256_read(at, size, h.modified)
            {
                return Ok(sum);
            }
        }
        let sha256 = sha256_here(at, stopped)?;
        // (Written to while it was read: what was read is of neither.)
        let after = std::fs::metadata(at).ok().as_ref().and_then(is);
        let mut sums = self.sums.0.lock_ok();
        sums.remove(at);
        if let Some((size, modified)) = after.filter(|a| Some(*a) == before)
            && !just_changed(modified)
        {
            let read = Instant::now();
            let sum = Sum {
                size,
                modified,
                sha256: sha256.clone(),
                read,
            };
            sums.insert(at.to_owned(), sum);
        }
        Ok(sha256)
    }
}

fn just_changed(modified: SystemTime) -> bool {
    let ago = SystemTime::now().duration_since(modified);
    ago.unwrap_or_else(|ahead| ahead.duration()) < JUST_CHANGED
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::UNIX_EPOCH;

    fn put(at: &Path, body: &str, modified: u64) -> Here {
        std::fs::write(at, body).unwrap();
        let f = std::fs::File::options().write(true).open(at).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(modified))
            .unwrap();
        Here {
            size: body.len() as u64,
            modified,
        }
    }

    /// The SHA-256 `known` says of `at`, and whether the file was read for it.
    fn told(known: &Known, at: &Path, h: &Here) -> (String, bool) {
        let asked = Cell::new(false);
        let sum = known.sha256(at, h, &|| {
            asked.set(true);
            false
        });
        (sum.unwrap(), asked.get())
    }

    fn sum(body: &str) -> String {
        idn_open_protocol::hash::sha256_hex(body.as_bytes())
    }

    /// A file read once isn't read again while its size and time are the same; changed, or
    /// with every file to be checked, it is.
    #[test]
    fn a_file_is_read_once_until_it_changes() {
        let d = idn_common::testing::TempDir::new("idn-cloud-known-sums");
        let at = d.join("a.wav");
        let known = Known::default();
        let h = put(&at, "sound", 1_000);
        assert_eq!(told(&known, &at, &h), (sum("sound"), true));
        assert_eq!(told(&known, &at, &h), (sum("sound"), false));
        // Changed at the same size: its time says so.
        let h = put(&at, "SOUND", 1_001);
        assert_eq!(told(&known, &at, &h), (sum("SOUND"), true));
        // Damaged on the disk, its size and time as they were: only a check finds it.
        let h = put(&at, "S0UND", 1_001);
        assert_eq!(told(&known, &at, &h), (sum("SOUND"), false));
        let check = Known {
            check_files: true,
            ..known.clone()
        };
        assert_eq!(told(&check, &at, &h), (sum("S0UND"), true));
        // (What the check read is what is known from then on.)
        assert_eq!(told(&known, &at, &h), (sum("S0UND"), false));
        assert_eq!(told(&check, &at, &h), (sum("S0UND"), true));
    }

    /// A file just written isn't kept: it may be written again within its time's precision.
    #[test]
    fn a_file_just_written_is_read_again() {
        let d = idn_common::testing::TempDir::new("idn-cloud-known-new");
        let at = d.join("a.wav");
        std::fs::write(&at, "sound").unwrap();
        let h = Here {
            size: 5,
            modified: 0,
        };
        let known = Known::default();
        assert!(told(&known, &at, &h).1);
        assert!(told(&known, &at, &h).1);
    }

    /// A look and a merge go by the SHA-256 the library's index read from the file; a replace
    /// reads the file, as does a check of every file.
    #[test]
    fn the_librarys_index_is_gone_by_but_for_a_replace() {
        let d = idn_common::testing::TempDir::new("idn-cloud-known-index");
        let dir = d.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        let at = dir.join("a.bin");
        let h = put(&at, "sound", 1_000);
        let library = LibraryServer::open(&dir, "Lib").unwrap();
        library.rescan();
        let until = Instant::now() + Duration::from_secs(60);
        while library.sha256_read(&at, h.size, h.modified).is_none() {
            assert!(Instant::now() < until, "never read by the library");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(library.sha256_read(&at, h.size, h.modified + 1), None);
        assert_eq!(library.sha256_read(&at, h.size + 1, h.modified), None);
        let known = |check_files| Known {
            library: Some(library.clone()),
            check_files,
            ..Known::default()
        };
        for mode in [None, Some(Mode::Merge)] {
            assert!(!told(&known(false).for_mode(mode), &at, &h).1);
            assert!(told(&known(true).for_mode(mode), &at, &h).1);
        }
        let replace = known(false).for_mode(Some(Mode::Replace));
        assert!(told(&replace, &at, &h).1);
    }
}
