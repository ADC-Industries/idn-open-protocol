//! The desk's own files as it last read or wrote them: before one is written over, it is
//! looked at. Another file in its place (the disk of the state folder mounted after the
//! desk started, a file restored by hand) is not written over with what this desk holds.

use super::*;
use std::hash::{Hash as _, Hasher as _};

/// The files looked at before they are written.
const FILES: [&str; 6] = [
    DESK_FILE,
    SNAPSHOTS_FILE,
    SNAPSHOT_ORDER_FILE,
    PRESETS_FILE,
    SWITCHERS_FILE,
    DELAYS_FILE,
];

/// A file as the file system has it, looked at without reading it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stamp {
    len: u64,
    changed: Option<std::time::SystemTime>,
    /// Which file it is (0 where the system doesn't say).
    id: u64,
}

impl Stamp {
    /// `None`: no file there (or none that can be looked at now).
    fn of(path: &std::path::Path) -> Option<Stamp> {
        let m = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
        #[cfg(unix)]
        let id = std::os::unix::fs::MetadataExt::ino(&m);
        #[cfg(not(unix))]
        let id = 0;
        Some(Stamp {
            len: m.len(),
            changed: m.modified().ok(),
            id,
        })
    }
}

fn sum_of(b: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    b.hash(&mut h);
    h.finish()
}

/// The file at `path` as it is now (`None`: there is none, or it can't be read).
fn read_now(path: &std::path::Path) -> Option<(Stamp, u64)> {
    let s = Stamp::of(path)?;
    Some((s, sum_of(&std::fs::read(path).ok()?)))
}

/// Each file as last read or written by this desk (none in it: there was none).
#[derive(Default)]
pub(super) struct StateFiles {
    seen: Mutex<BTreeMap<&'static str, (Stamp, u64)>>,
    /// The files kept aside as this desk started: damaged ones, or ones with a part this
    /// build can't read. Each: the file, and the name it is kept under.
    aside: Vec<(&'static str, String)>,
    /// The disk each file was last written on by this desk ([`idn_common::fsutil::disk_of`]).
    written: Mutex<BTreeMap<&'static str, Option<u64>>>,
}

impl StateFiles {
    /// The files in `dir` as they are now, before the desk reads them.
    pub(super) fn as_found(dir: Option<&std::path::Path>) -> StateFiles {
        let files = StateFiles::default();
        for file in dir.map_or(&[][..], |_| &FILES[..]) {
            files.note(dir, file);
        }
        files
    }

    /// The copies kept aside in `dir`, by file.
    pub(super) fn aside_in(dir: Option<&std::path::Path>) -> Vec<(&'static str, String)> {
        let Some(dir) = dir else {
            return Vec::new();
        };
        FILES
            .iter()
            .flat_map(|&file| {
                idn_common::fsutil::set_aside_copies(&dir.join(file))
                    .into_iter()
                    .filter_map(move |p| Some((file, p.file_name()?.to_str()?.to_owned())))
            })
            .collect()
    }

    /// Those of `now` that weren't there `before` the desk read its files are the ones it
    /// set aside.
    pub(super) fn set_aside(
        &mut self,
        before: &[(&'static str, String)],
        now: Vec<(&'static str, String)>,
    ) {
        self.aside = now;
        self.aside.retain(|a| !before.contains(a));
    }

    /// What was set aside as the desk started ([`StateFiles::set_aside`]).
    pub(super) fn aside(&self) -> &[(&'static str, String)] {
        &self.aside
    }

    /// `file` as it is now is this desk's: about to be read, or just written.
    pub(super) fn note(&self, dir: Option<&std::path::Path>, file: &'static str) {
        let Some(path) = dir.map(|d| d.join(file)) else {
            return;
        };
        let mut seen = self.seen.lock_ok();
        match read_now(&path) {
            Some(n) => seen.insert(file, n),
            None => seen.remove(file),
        };
    }

    /// Whether there was a `file` that could be looked at.
    pub(super) fn found(&self, file: &str) -> bool {
        self.seen.lock_ok().contains_key(file)
    }

    /// Whether the `file` there now came with a disk: this desk wrote none, or wrote it on
    /// another disk (the folder the disk is mounted on now).
    pub(super) fn came_with_its_disk(
        &self,
        dir: Option<&std::path::Path>,
        file: &'static str,
    ) -> bool {
        let Some(was) = self.written.lock_ok().get(file).copied() else {
            return true;
        };
        let now = dir.and_then(|d| idn_common::fsutil::disk_of(&d.join(file)));
        was.is_some() && now.is_some() && was != now
    }

    /// Whether another file has taken the place of `file`. (One that is gone is not: it is
    /// written again. The same bytes under another time or number aren't either: some file
    /// systems give those anew.)
    pub(super) fn replaced(&self, dir: Option<&std::path::Path>, file: &'static str) -> bool {
        let Some(path) = dir.map(|d| d.join(file)) else {
            return false;
        };
        let mut all = self.seen.lock_ok();
        let Some(now) = Stamp::of(&path) else {
            return false;
        };
        let seen = all.get(file).copied();
        if seen.is_some_and(|(s, _)| s == now) {
            return false;
        }
        let Ok(b) = std::fs::read(&path) else {
            // (Can't be read now: not known to be ours, so not written over.)
            return true;
        };
        let sum = sum_of(&b);
        if seen.is_none_or(|(_, was)| was != sum) {
            return true;
        }
        all.insert(file, (now, sum));
        false
    }
}

/// `file` looked at before it is written: another in its place is noted as one the desk
/// hasn't read ([`file_known`] reads the lists again; the desk and its switchers are taken
/// by [`late_settings`], or when it starts again).
pub(super) fn look(sh: &Shared, file: &'static str) {
    // (One not read already is said, and isn't written.)
    if sh.unread.lock_ok().contains_key(file)
        || !sh.files.replaced(sh.cfg.state_dir.as_deref(), file)
    {
        return;
    }
    let why = format!(
        "another {file} is in the desk's state folder than the one it read or wrote last \
         (its disk came later, or it was put there by hand)"
    );
    let why = match file {
        DESK_FILE | SWITCHERS_FILE => late_settings::found(sh, file, &why),
        _ => why,
    };
    idn_open_protocol::log::log(&format!("mixer: {why}: it isn't written over"));
    sh.unread.lock_ok().insert(file, why);
    sh.version.bump();
}

/// `data` written whole as `file` in the desk's state folder `dir`, and noted as this
/// desk's.
pub(super) fn write(
    sh: &Shared,
    dir: &std::path::Path,
    file: &'static str,
    data: &[u8],
) -> io::Result<()> {
    let path = dir.join(file);
    // (Held over both: a look in between would take the new file for another's.)
    let mut seen = sh.files.seen.lock_ok();
    let done = std::fs::create_dir_all(dir)
        // (Whole or not at all: a power cut mid-write lost every snapshot.)
        .and_then(|()| idn_common::fsutil::write_atomic(&path, data));
    if done.is_ok() {
        let disk = idn_common::fsutil::disk_of(&path);
        sh.files.written.lock_ok().insert(file, disk);
    }
    // (After an error too: the new file may be in place, its folder not yet synced.)
    match read_now(&path) {
        Some(n) => seen.insert(file, n),
        None => seen.remove(file),
    };
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file that came after the desk looked (its disk mounted late) is not the desk's;
    /// its own write is, and so is the same content under another time.
    #[test]
    fn another_file_in_its_place_is_seen() {
        let dir = std::env::temp_dir().join(format!(
            "idn-desk-files-{}",
            idn_open_protocol::random::token_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let at = Some(dir.as_path());
        let files = StateFiles::as_found(at);
        assert!(!files.replaced(at, DESK_FILE));
        std::fs::write(dir.join(DESK_FILE), "{\"a\": 1}").unwrap();
        assert!(files.replaced(at, DESK_FILE));
        files.note(at, DESK_FILE);
        assert!(!files.replaced(at, DESK_FILE));
        // The same bytes written again: still its own.
        std::fs::remove_file(dir.join(DESK_FILE)).unwrap();
        std::fs::write(dir.join(DESK_FILE), "{\"a\": 1}").unwrap();
        assert!(!files.replaced(at, DESK_FILE));
        // Gone, or a folder in its place: nothing to be kept.
        std::fs::remove_file(dir.join(DESK_FILE)).unwrap();
        assert!(!files.replaced(at, DESK_FILE));
        std::fs::write(dir.join(DESK_FILE), "{\"a\": 2}").unwrap();
        assert!(files.replaced(at, DESK_FILE));
        // None of its own there: the file came with its disk; nor on the disk it wrote on.
        assert!(files.came_with_its_disk(at, DESK_FILE));
        let disk = idn_common::fsutil::disk_of(&dir);
        files.written.lock_ok().insert(DESK_FILE, disk);
        assert!(!files.came_with_its_disk(at, DESK_FILE));
        if let Some(d) = disk {
            files.written.lock_ok().insert(DESK_FILE, Some(d ^ 1));
            assert!(files.came_with_its_disk(at, DESK_FILE));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
