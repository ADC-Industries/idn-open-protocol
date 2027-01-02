//! Files written whole or not at all: a temporary file of its own beside the target, on
//! disk, then renamed over it. A crash or a power cut leaves the old file or the new one,
//! never half of one (the switcher's inputs and setups were written in place, so a crash
//! mid-write could lose them all).

use crate::code::{Code, Refusal};
use crate::sync::LockOk;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Writes `data` to `path` whole, creating parent folders. A file that already holds
/// exactly `data` is left alone (each write is a sync to the disk).
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    put(path, data, false, true)
}

/// [`write_atomic`] in `std::fs::write`'s shape, to put in its place.
pub fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> io::Result<()> {
    put(path.as_ref(), data.as_ref(), false, true)
}

/// A saved file read back for a program's state: `Ok(Some(..))` as `parse` makes it,
/// `Ok(None)` when there is none yet (a fresh start). A file that `parse` refuses (a power
/// cut mid-write, a newer build's file) is set aside as `NAME.bad-SECS-PID-N` so the
/// program's next save can't write over it — the person's setup kept to look at or put
/// back — and `Err` says so, for the caller to log. (Each of these files read as "none" on
/// any error before: the program started fresh and saved that over the setup, with no line
/// anywhere.)
///
/// A file that is there but can't be read (out of file handles, a disk error, the wrong
/// access) may be a good one: it stays where it is, and `Err` says so. A later load reads
/// it again; the next write here to that path sets it aside first, and fails when it
/// can't. (A good file was moved away on a passing read error, and stayed away.)
///
/// Set aside only when it is still the file that was read (its length, modified time and,
/// on Unix, inode the same just before the move): one another program saved meanwhile is
/// left where it is, and `Err` says that instead. A set-aside copy never replaces another
/// (a name of its own per process and per call, made by a hard link, else a rename to a
/// name checked free), and the newest [`KEEP_SET_ASIDE`] per file name are kept, the
/// older removed ([`load_saved_keeping`] to keep another number).
///
/// A read that fails is tried twice more (a moment apart) before the file counts as
/// unreadable: a passing failure (out of file handles, an interrupted read) is not taken
/// for a damaged file.
///
/// For files the program saves itself, through the writes here ([`write`],
/// [`write_private`], [`write_quick`]). A file only people write (a hand-edited setting
/// the program never saves) is read with [`load_json_readonly`], which never moves it. A
/// caller that never goes on without a file that can't be read (rather than starting
/// without it and saving over it) uses [`read_or_busy`], [`read_saved`] or
/// [`load_saved_in_place`]: every file whose loss would cost something.
pub fn load_saved<T>(
    path: &Path,
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<Option<T>, String> {
    load_saved_keeping(path, KEEP_SET_ASIDE, parse)
}

/// How many set-aside copies of one file [`load_saved`] keeps (the newest); a file that
/// keeps failing doesn't fill the disk with them.
pub const KEEP_SET_ASIDE: usize = 5;

/// [`load_saved`], keeping the newest `keep` set-aside copies (at least 1: the one just
/// made) instead of [`KEEP_SET_ASIDE`].
pub fn load_saved_keeping<T>(
    path: &Path,
    keep: usize,
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<Option<T>, String> {
    load_saved_as(path, keep, true, remove, parse).into_result()
}

/// What a saved file gave ([`read_saved`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Saved<T> {
    /// As saved; `None`: no such file yet.
    Read(Option<T>),
    /// It reads but is damaged, and a copy of it is set aside: there is none now, and a new
    /// one may be saved. (Also where the original couldn't be removed: the save replaces
    /// it.) Why, for the log.
    Damaged(String),
    /// There, but it can't be read now, or its damaged content couldn't be kept: left in
    /// place, and nothing may be saved over it, nor may it be taken for none. Why.
    Unread(String),
}

impl<T> Saved<T> {
    fn into_result(self) -> Result<Option<T>, String> {
        match self {
            Saved::Read(t) => Ok(t),
            Saved::Damaged(why) | Saved::Unread(why) => Err(why),
        }
    }
}

/// [`load_saved`] for a caller that never goes on or saves without a file that can't be
/// read, told apart from a damaged one: a file that reads but `parse` refuses is set aside
/// as there; one that can't be read at all is left where it is, and the next write isn't
/// told to keep it: the caller refuses that write. A good read here doesn't undo what
/// [`load_saved`] noted: whoever went on without the file may still save.
pub fn read_saved<T>(path: &Path, parse: impl FnOnce(&[u8]) -> Option<T>) -> Saved<T> {
    load_saved_as(path, KEEP_SET_ASIDE, false, remove, parse)
}

/// [`read_saved`] for a caller that fails its request on either.
pub fn load_saved_in_place<T>(
    path: &Path,
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<Option<T>, String> {
    read_saved(path, parse).into_result()
}

/// [`read_saved`] for a program that keeps what a file holds in memory, and saves it: `say`
/// is given the line for the log, a damaged file's as it is set aside, an unreadable one's
/// once until it is read ([`crate::log::file_trouble`]). `Ok(None)`: none yet, or it was
/// damaged. `Err` ([`Code::Busy`]): it can't be read now, and nothing may be saved over it;
/// [`Unread`] keeps that.
pub fn read_or_busy<T>(
    path: &Path,
    say: impl FnOnce(&str),
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<Option<T>, Refusal> {
    let read = match read_saved(path, parse) {
        Saved::Read(t) => t,
        Saved::Damaged(why) => {
            say(&why);
            None
        }
        Saved::Unread(why) => {
            if crate::log::file_trouble(path, Some(&why)) {
                say(&why);
            }
            return Err(Code::Busy.why(format!(
                "what is saved can't be read now, and is not written over: {why}"
            )));
        }
    };
    crate::log::file_trouble(path, None);
    Ok(read)
}

/// The disk `path` (a file or a folder) is on, as the system numbers it: another number is
/// another disk. `None`: `path` isn't there, or the system doesn't say.
#[cfg(unix)]
pub fn disk_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).ok().map(|m| m.dev())
}

/// The disk `path` (a file or a folder) is on, by its volume's serial number: another number
/// is another disk. `None`: `path` isn't there, or the system doesn't say.
#[cfg(windows)]
pub fn disk_of(path: &Path) -> Option<u64> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetVolumePathNameW(file: *const u16, volume: *mut u16, len: u32) -> i32;
        fn GetVolumeInformationW(
            root: *const u16,
            name: *mut u16,
            name_len: u32,
            serial: *mut u32,
            longest: *mut u32,
            flags: *mut u32,
            system: *mut u16,
            system_len: u32,
        ) -> i32;
    }
    // (Its links followed; not there: an error, where the volume of the folder above it
    // would be given.)
    let full = std::fs::canonicalize(path).ok()?;
    let full = crate::win::wide_os(full.as_os_str());
    let mut volume = vec![0u16; full.len().max(64) + 2];
    let mut serial = 0u32;
    let none = std::ptr::null_mut();
    // SAFETY: `full` ends in a NUL, and so does what is written to `volume`, whose length is
    // given; the serial number is ours to fill, and every other result is not asked for.
    let told = unsafe {
        GetVolumePathNameW(full.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) != 0
            && GetVolumeInformationW(
                volume.as_ptr(),
                none,
                0,
                &mut serial,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                none,
                0,
            ) != 0
    };
    told.then_some(u64::from(serial))
}

/// (Not told on this system.)
#[cfg(not(any(unix, windows)))]
pub fn disk_of(_path: &Path) -> Option<u64> {
    None
}

/// Whether another disk or share than its parent folder's is at `path`: a disk mounted there.
/// (`/`, and a drive's own root, is not one here; nor is what [`disk_of`] can't tell.)
pub fn is_mount_point(path: &Path) -> bool {
    let up = path.parent().and_then(disk_of);
    up.is_some_and(|up| disk_of(path).is_some_and(|own| own != up))
}

/// How long after a file that couldn't be read a look at what it holds tries it again
/// ([`Unread::look`]).
const READ_AGAIN: Duration = Duration::from_secs(5);

/// Beside what a program keeps of a saved file in memory: whether that file couldn't be read
/// ([`read_or_busy`]), so what is in memory isn't what is saved, and when it was last tried.
/// Every change reads it again first ([`Unread::again`]) and is refused while it can't be.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Unread(Option<Instant>);

impl Unread {
    /// What a start's `read` gave: what to go on with (the default while the file can't be
    /// read), and whether it couldn't be.
    pub fn start<T: Default>(read: Result<Option<T>, Refusal>) -> (T, Unread) {
        match read {
            Ok(t) => (t.unwrap_or_default(), Unread(None)),
            Err(_) => (T::default(), Unread(Some(Instant::now()))),
        }
    }

    /// Whether the file couldn't be read when last tried.
    pub fn is(&self) -> bool {
        self.0.is_some()
    }

    /// Whether it couldn't, and a look tries it again now ([`Unread::look`]).
    pub fn due(&self) -> bool {
        self.0.is_some_and(|t| t.elapsed() >= READ_AGAIN)
    }

    /// Before a change, or a save: a file that couldn't be read tried again with `read`.
    /// `Ok(Some(..))`: what it holds, to be taken up in place of what is in memory;
    /// `Ok(None)`: it was read before. The error: it still can't be read, and the change or
    /// the save isn't to be made.
    pub fn again<T: Default>(
        &mut self,
        read: impl FnOnce() -> Result<Option<T>, Refusal>,
    ) -> Result<Option<T>, Refusal> {
        if self.0.is_none() {
            return Ok(None);
        }
        let read = read();
        self.0 = read.is_err().then(Instant::now);
        read.map(|t| Some(t.unwrap_or_default()))
    }

    /// [`Unread::again`] for a look or a tick: tried a few seconds apart, and what the file
    /// holds given once it can be read.
    pub fn look<T: Default>(
        &mut self,
        read: impl FnOnce() -> Result<Option<T>, Refusal>,
    ) -> Option<T> {
        match self.due() {
            true => self.again(read).ok().flatten(),
            false => None,
        }
    }

    /// The next [`Unread::look`] tries at once (for a test).
    #[doc(hidden)]
    pub fn look_now(&mut self) {
        self.0 = self.0.map(|t| t.checked_sub(READ_AGAIN).unwrap_or(t));
    }
}

/// Whether there is a file at `path`, or no telling.
pub fn still_there(path: &Path) -> bool {
    !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

/// The files [`load_saved`] found but couldn't read, their callers gone on without them,
/// and how many set-aside copies of each are kept: [`put`] sets such a file aside before it
/// replaces it.
static UNREAD: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

/// The file read, tried again twice on an error but "not found" (a passing failure).
pub fn read_retrying(path: &Path) -> io::Result<Vec<u8>> {
    let mut last = None;
    for pause_ms in [0, 20, 80] {
        if pause_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(pause_ms));
        }
        match std::fs::read(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => last = Some(e),
            r => return r,
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::Other)))
}

/// [`load_saved_keeping`], and whether the caller goes on without a file that can't be read
/// at all (`goes_on`): it is then set aside before the next write to `path`. `remove`
/// removes the original of a copy set aside.
fn load_saved_as<T>(
    path: &Path,
    keep: usize,
    goes_on: bool,
    remove: fn(&Path) -> io::Result<()>,
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> Saved<T> {
    let before = stamp(path);
    let damaged = match read_retrying(path) {
        Ok(b) => match parse(&b) {
            Some(t) => {
                if goes_on {
                    UNREAD.lock_ok().remove(path);
                }
                return Saved::Read(Some(t));
            }
            None => b,
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if goes_on {
                UNREAD.lock_ok().remove(path);
            }
            return Saved::Read(None);
        }
        Err(e) if goes_on => {
            UNREAD.lock_ok().insert(path.to_path_buf(), keep);
            return Saved::Unread(format!(
                "{}: {e}; left in place (set aside before the next save)",
                path.display()
            ));
        }
        Err(e) => return Saved::Unread(format!("{}: {e}; left in place", path.display())),
    };
    let why = "can't be read as a saved file of this build";
    // Still the file that was read? (Saved anew meanwhile, by another program or another
    // thread: that one is good as far as anyone knows, and not moved.)
    if before.is_none() || stamp(path) != before {
        return Saved::Unread(format!(
            "{}: {why}; it changed while being read (saved meanwhile?): left in place, not set aside",
            path.display()
        ));
    }
    let mut moved = Err(io::Error::from(io::ErrorKind::AlreadyExists));
    // (Copied aside already, the original not removed then: no second copy of it.)
    let copied = set_aside_copies(path)
        .pop()
        .filter(|c| std::fs::read(c).is_ok_and(|b| b == damaged));
    if let Some(aside) = copied {
        moved = Ok((aside, remove(path).err()));
    } else {
        for _ in 0..8 {
            let aside = aside_name(path);
            match move_aside(path, &aside, remove) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                r => {
                    moved = r.map(|left| (aside, left));
                    break;
                }
            }
        }
    }
    match moved {
        Ok((aside, left)) => {
            trim_set_asides(path, &aside, keep);
            Saved::Damaged(match left {
                None => format!(
                    "{}: {why}; set aside as {} (started without it)",
                    path.display(),
                    aside.display()
                ),
                Some(e) => format!(
                    "{}: {why}; copied aside as {} (started without it; the original couldn't be removed: {e})",
                    path.display(),
                    aside.display()
                ),
            })
        }
        Err(e) => Saved::Unread(format!(
            "{}: {why}; couldn't set it aside ({e}): {}",
            path.display(),
            match goes_on {
                true => "a save may write over it",
                false => "left in place",
            }
        )),
    }
}

/// The original of a set-aside copy removed (as [`load_saved_as`] is given it).
fn remove(path: &Path) -> io::Result<()> {
    std::fs::remove_file(path)
}

/// The file at `path` kept under a set-aside name just before a write replaces it: by a
/// hard link, so it is never missing in between, else by a rename. The name, and whether
/// it was renamed; `None` when there is no file.
fn keep_unread(path: &Path) -> io::Result<Option<(PathBuf, bool)>> {
    for _ in 0..8 {
        let aside = aside_name(path);
        let kept = match std::fs::hard_link(path, &aside) {
            Ok(()) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(e),
            Err(_) if std::fs::symlink_metadata(&aside).is_ok() => continue,
            Err(_) => std::fs::rename(path, &aside).map(|()| true),
        };
        return match kept {
            Ok(renamed) => Ok(Some((aside, renamed))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// The written temporary file `tmp` renamed over `path`; a file there that a load couldn't
/// read ([`UNREAD`]) is set aside first. When that or the rename fails, `path` is as it was
/// and still counts as unread.
fn replace(tmp: &Path, path: &Path) -> io::Result<()> {
    let mut unread = UNREAD.lock_ok();
    let Some(&keep) = unread.get(path) else {
        drop(unread);
        return std::fs::rename(tmp, path);
    };
    // (The hold kept meanwhile: another write to `path` would find the new file and set
    // that one aside.)
    let kept = keep_unread(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "{}: couldn't be read before and can't be set aside, not written over: {e}",
                path.display()
            ),
        )
    })?;
    if let Err(e) = std::fs::rename(tmp, path) {
        if let Some((aside, renamed)) = kept {
            let _ = if renamed {
                std::fs::rename(&aside, path)
            } else {
                std::fs::remove_file(&aside)
            };
        }
        return Err(e);
    }
    unread.remove(path);
    drop(unread);
    if let Some((aside, _)) = kept {
        trim_set_asides(path, &aside, keep);
        crate::log::log_or_stderr(&format!(
            "{}: couldn't be read before; set aside as {} and saved anew",
            path.display(),
            aside.display()
        ));
    }
    Ok(())
}

/// A set-aside name for `path` no other has had: `NAME.bad-SECS-PID-N`, `N` counting
/// across the process.
fn aside_name(path: &Path) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".bad-{}-{}-{n}",
        crate::epoch::secs(),
        std::process::id()
    ));
    path.with_file_name(name)
}

/// The file at `path` kept as `kept` too, beside it, in place of what is there: for one
/// about to be written anew by [`write_atomic`], which puts a new file under its name and
/// leaves this one as it is. By a hard link (no byte copied, nothing to sync), else, where
/// the disk has none, by a copy. Not for a file that is written in place after: the two
/// names may be one file. Nothing is done when there is no file at `path`.
pub fn keep_as(path: &Path, kept: &Path) -> io::Result<()> {
    let tmp = temp_name(kept);
    if std::fs::hard_link(path, &tmp).is_ok() {
        let done = replace(&tmp, kept);
        // (Still there when the rename failed, or `kept` was this file already: a rename
        // over another name of the same file does nothing.)
        let _ = std::fs::remove_file(&tmp);
        if done.is_ok() {
            return Ok(());
        }
    }
    match std::fs::read(path) {
        Ok(old) => write_atomic(kept, &old),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The oldest set-aside copies of `path` removed, all but the newest `keep` (at least 1),
/// `just_made` never among them.
fn trim_set_asides(path: &Path, just_made: &Path, keep: usize) {
    let all = set_aside_copies(path);
    let extra = all.len().saturating_sub(keep.max(1));
    for old in all.iter().filter(|p| p.as_path() != just_made).take(extra) {
        let _ = std::fs::remove_file(old);
    }
}

/// A copy of `path` set aside beside it (its name as [`load_saved`]'s, the file itself
/// left in place), for a file read only in part (entries this build can't read left out):
/// what the next save drops is kept. Never over another copy (made new, with the file's
/// own mode on Unix, so a private file's copy is private too); the newest
/// [`KEEP_SET_ASIDE`] kept. On the disk before an older copy goes, and before this returns:
/// the caller saves the shorter file next. (A power cut could leave that file, an empty
/// copy, and the older good copy removed.) An error leaves no copy, and the older ones.
pub fn copy_aside(path: &Path) -> io::Result<PathBuf> {
    copy_aside_keeping(path, KEEP_SET_ASIDE)
}

/// [`copy_aside`], keeping the newest `keep` copies (at least 1: the one just made;
/// `usize::MAX`: all) instead of [`KEEP_SET_ASIDE`].
pub fn copy_aside_keeping(path: &Path, keep: usize) -> io::Result<PathBuf> {
    let data = std::fs::read(path)?;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;
        o.mode(mode);
    }
    for _ in 0..8 {
        let aside = aside_name(path);
        let mut f = match o.open(&aside) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            r => r?,
        };
        let written = f.write_all(&data).and_then(|()| f.sync_all());
        drop(f);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&aside);
            return Err(e);
        }
        sync_folder_of(&aside);
        trim_set_asides(path, &aside, keep);
        return Ok(aside);
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// A file's length, modified time and (Unix) inode: whether it is still the one read.
fn stamp(path: &Path) -> Option<(u64, Option<std::time::SystemTime>, u64)> {
    let m = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&m);
    #[cfg(not(unix))]
    let ino = 0;
    Some((m.len(), m.modified().ok(), ino))
}

/// `path` moved to `aside`, never over a file there: a hard link made (refused if the
/// name is taken) and the original removed by `remove` (`Ok(Some(e))` when it couldn't be:
/// the copy is safe all the same, as each save replaces the file rather than writing into
/// it). Where hard links can't be made (FAT, some shares), a rename to a name checked free.
fn move_aside(
    path: &Path,
    aside: &Path,
    remove: fn(&Path) -> io::Result<()>,
) -> io::Result<Option<io::Error>> {
    match std::fs::hard_link(path, aside) {
        Ok(()) => Ok(remove(path).err()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => {
            if std::fs::symlink_metadata(aside).is_ok() {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            std::fs::rename(path, aside).map(|()| None)
        }
    }
}

/// The damaged file at `path` moved to a set-aside name beside it (its name as
/// [`load_saved`]'s), for a file that isn't read whole here (a database): where it is now.
/// Never over another file, and no older copy is removed for it. An error leaves the file
/// where it is.
pub fn set_aside(path: &Path) -> io::Result<PathBuf> {
    for _ in 0..8 {
        let aside = aside_name(path);
        match move_aside(path, &aside, remove) {
            Ok(None) => return Ok(aside),
            // (Kept under both names: only the first one counts.)
            Ok(Some(e)) => {
                let _ = std::fs::remove_file(&aside);
                return Err(e);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// The set-aside copies of `path` ([`load_saved`]'s `NAME.bad-SECS-PID-N`), oldest
/// first.
pub fn set_aside_copies(path: &Path) -> Vec<PathBuf> {
    let Some(base) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{base}.bad-");
    let dir = match path.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(d) => d.to_path_buf(),
        None => PathBuf::from("."),
    };
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found: Vec<((u64, u64, u64), PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let rest = name.to_str()?.strip_prefix(&prefix)?;
            let mut parts = rest.split('-').map(|p| p.parse::<u64>().ok());
            let (secs, pid, n) = (parts.next()??, parts.next()??, parts.next()??);
            if parts.next().is_some() {
                return None;
            }
            Some(((secs, n, pid), e.path()))
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, p)| p).collect()
}

/// Removes every set-aside copy of `path` ([`set_aside_copies`]); how many went. For a
/// file holding a secret that was just removed (a sign-out, a password cleared): a
/// damaged copy set aside earlier mustn't keep it on the disk.
pub fn remove_set_asides(path: &Path) -> usize {
    set_aside_copies(path)
        .iter()
        .filter(|p| std::fs::remove_file(p).is_ok())
        .count()
}

/// A saved JSON file read back as `T`: [`load_saved`] with serde_json, so a file that is
/// there but damaged (or another build's shape) is set aside as `NAME.bad-SECS-PID-N`,
/// never read as "none" and then saved over; one that can't be read stays, set aside only
/// before the next save. `Ok(None)` when there is none yet; `Err` (`InvalidData`) says
/// which, for the caller to log before it starts without it. Use it for every file a
/// program reads its state from and saves.
pub fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    load_saved(path, |b| serde_json::from_slice(b).ok()).map_err(crate::err::invalid_data)
}

/// A JSON file only people write, which the program reads but never saves (a hand-edited
/// setting such as the ASIO driver's `asio.json`): read as `T` and never moved, as there
/// is no save of the program's to protect it from, and the person's file stays where
/// they look for it. `Ok(None)` when there is none; `Err` names the file and, for a
/// damaged one (`InvalidData`), the line and column the reading stopped at, for the
/// caller to log before it goes on with its defaults.
///
/// Which to use: a file the program writes, even now and then (a panel's or the
/// program's own save) → [`load_json`]; a file nothing of ours ever writes →
/// this.
pub fn load_json_readonly<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let b = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    };
    // (serde's message ends "at line L column C".)
    serde_json::from_slice(&b).map(Some).map_err(|e| {
        crate::err::invalid_data(format_args!(
            "{}: {e} (the file left as it is)",
            path.display()
        ))
    })
}

/// As [`write`], without waiting for the disk: for a file rewritten every second or so
/// (a download's progress), whole when read but possibly the one before after a power
/// cut.
pub fn write_quick(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> io::Result<()> {
    put(path.as_ref(), data.as_ref(), false, false)
}

/// As [`write_atomic`], readable by this user only from the first byte (keys, hashes).
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    put(path, data, true, true)
}

/// The private file at `path` written anew as `change` makes it of what it holds, whole or not
/// at all. This user's own: as [`write_private`]. On Unix one that another account owns (root
/// working on a service's folder) stays that account's, or is left as it was with an error
/// ([`OwnedDir::rewrite`]).
pub fn rewrite_private(path: &Path, change: impl FnOnce(&[u8]) -> Vec<u8>) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid has no preconditions and can't fail.
        if std::fs::metadata(path)?.uid() != unsafe { libc::geteuid() } {
            let name = path.file_name().and_then(|n| n.to_str());
            let (Some(dir), Some(name)) = (path.parent(), name) else {
                return Err(io::Error::other(format!("{}: not a file", path.display())));
            };
            return OwnedDir::open(dir)
                .and_then(|d| d.rewrite(name, change))
                .map_err(|e| {
                    io::Error::new(e.kind(), format!("{}: left as it was: {e}", path.display()))
                });
        }
    }
    write_private(path, &change(&std::fs::read(path)?))
}

/// The file at `path`, one only this user should have (a key). On Unix one of this user's
/// that others may read or change (put back by a copy that keeps no modes) is made private
/// again, mode 0600, which is logged. One that another account owns (a container's volume),
/// or that can't be made private (a mount without modes of its own), is used all the same,
/// with a line in the log at each read that says who can read it and what to do. Root reads
/// any owner's (its commands work on a service's folder) without that line. Windows: read as
/// it is; there a file's access list comes from its folder's ([`lock_down_dir`]).
pub fn read_private(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(path)?;
    #[cfg(unix)]
    keep_private(&f, path)?;
    let mut b = Vec::new();
    f.read_to_end(&mut b)?;
    Ok(b)
}

/// As [`read_private`], for a file that something else opens (a database): one there is made
/// private again, or used with the same line in the log. Not a file: left alone.
pub fn make_private(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if std::fs::metadata(path)?.is_file() {
        keep_private(&std::fs::File::open(path)?, path)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// The open file `f` at `path` made private if it is this user's and others may read or
/// change it; logged, as is one that stays open to them ([`read_private`]).
#[cfg(unix)]
fn keep_private(f: &std::fs::File, path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    // (Asked and changed on the open file: another can't be put in its place in between.)
    let m = f.metadata()?;
    // SAFETY: geteuid has no preconditions and can't fail.
    let me = unsafe { libc::geteuid() };
    let was = m.mode() & 0o777;
    let mine = me == 0 || m.uid() == me;
    let mut now = was;
    if mine && was & 0o077 != 0 {
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        // (Looked at again: some mounts take the change and keep their own mode.)
        now = f.metadata()?.mode() & 0o777;
    }
    if !mine || now & 0o077 != 0 {
        crate::log::log_or_stderr(&not_private(path, m.uid(), me, now));
    } else if now != was {
        crate::log::log_or_stderr(&format!(
            "{}: a private file that was open to other accounts (mode {was:03o}): made \
             private (600); replace the secrets in it if someone may have read them",
            path.display()
        ));
    }
    Ok(())
}

/// The line for a private file used though other accounts can read it: user `owner`'s, of
/// mode `mode`, read by user `me`.
#[cfg(unix)]
fn not_private(path: &Path, owner: u32, me: u32, mode: u32) -> String {
    format!(
        "WARNING: {}: a private file that other accounts can read (owner: user {owner}, mode \
         {mode:03o}; this is user {me}): whoever reads it has the secrets in it. It is used all \
         the same; give it to this account (chown {me}) and chmod 600 it",
        path.display()
    )
}

/// Folder `dir` made if missing and kept to this user: on Unix narrowed to mode 0700 when
/// this user owns it and its mode is wider (a folder made earlier with a wider mode).
/// A link there (a symlink to another disk, systemd's `StateDirectory` under
/// `DynamicUser`, a Windows junction putting a ProgramData folder on D:) is followed and
/// its target worked on; a link whose target is missing is an error. A folder another
/// account owns is left as it is (its mode isn't this user's to change, and trying was an
/// error on a folder this user may write but doesn't own): `Ok(false)`, for the caller to
/// log if it matters; `Ok(true)` otherwise. Windows: only made, `Ok(true)` (a folder's
/// own list inherits from the user's profile or the service's state folder;
/// [`lock_down_dir`] is the machine-wide lock-down for ProgramData).
pub fn private_dir(dir: &Path) -> io::Result<bool> {
    let target = if std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        std::fs::canonicalize(dir).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("{}: a link whose target can't be found: {e}", dir.display()),
            )
        })?
    } else {
        dir.to_path_buf()
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&target)?;
        let m = std::fs::metadata(&target)?;
        // SAFETY: geteuid has no preconditions and can't fail.
        if m.uid() != unsafe { libc::geteuid() } {
            return Ok(false);
        }
        // (Made earlier with a wider mode: narrowed; left alone when already narrow, so
        // no change, and no error, on every call.)
        if m.mode() & 0o077 != 0 {
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(&target)?;
        Ok(true)
    }
}

/// A temporary name beside `path` for one write: the process, a count, and bits of the
/// process's random hash seed (not guessed in advance by another account).
fn temp_name(path: &Path) -> PathBuf {
    use std::hash::{BuildHasher, Hasher};
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(n);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".{}.{n}.{:016x}.tmp",
        std::process::id(),
        h.finish()
    ));
    path.with_file_name(name)
}

/// Whether `name` is one [`temp_name`] makes: `NAME.PID.N.HASH.tmp`, `PID` and `N` in
/// digits, `HASH` 16 small hex digits, `NAME` not empty.
fn is_temp_name(name: &str) -> bool {
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some(rest) = name.strip_suffix(".tmp") else {
        return false;
    };
    let Some((rest, hash)) = rest.rsplit_once('.') else {
        return false;
    };
    if hash.len() != 16 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    let Some((rest, n)) = rest.rsplit_once('.') else {
        return false;
    };
    let Some((base, pid)) = rest.rsplit_once('.') else {
        return false;
    };
    all_digits(n) && all_digits(pid) && !base.is_empty()
}

/// How old a leftover temporary file must be before [`remove_stale_temps`] removes it, by
/// default: one hour (no write takes that long).
pub const STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// The shortest age `IDN_TEMP_LEFTOVER_S` may set: ten minutes, so a slow write of a big
/// file is never taken for a leftover.
const STALE_TEMP_AGE_LEAST: std::time::Duration = std::time::Duration::from_secs(600);

/// How deep in a folder [`remove_stale_temps`] looks, and how many entries at most it
/// reads in all (a folder of recordings doesn't keep it busy).
const STALE_TEMP_DEPTH: usize = 4;
const STALE_TEMP_MOST_ENTRIES: usize = 20_000;

/// The age [`remove_stale_temps_once`] uses: `IDN_TEMP_LEFTOVER_S` (seconds, at least
/// 600), else [`STALE_TEMP_AGE`].
pub fn stale_temp_age() -> std::time::Duration {
    crate::switches::value("IDN_TEMP_LEFTOVER_S")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(std::time::Duration::from_secs)
        .map_or(STALE_TEMP_AGE, |d| d.max(STALE_TEMP_AGE_LEAST))
}

/// Removes the temporary files a write here ([`write_atomic`], [`write_private`],
/// [`write_quick`]) left behind when its process died mid-write: in `dir` and the folders
/// in it (a few levels deep), only files named as those writes name them
/// (`NAME.PID.N.HASH.tmp`) and last changed more than `older_than` ago. A link is never
/// followed (neither a linked folder entered nor a linked file removed; `dir` itself is
/// used as given), and nothing outside `dir` is looked at. How many went.
pub fn remove_stale_temps(dir: &Path, older_than: std::time::Duration) -> usize {
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    let mut seen = 0;
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > STALE_TEMP_MOST_ENTRIES {
                return removed;
            }
            // (The entry's own type: a link is a link here, not what it points to.)
            let Ok(t) = e.file_type() else {
                continue;
            };
            if t.is_dir() {
                if depth + 1 < STALE_TEMP_DEPTH {
                    stack.push((e.path(), depth + 1));
                }
                continue;
            }
            if !t.is_file() || !e.file_name().to_str().is_some_and(is_temp_name) {
                continue;
            }
            let p = e.path();
            let old = std::fs::symlink_metadata(&p).is_ok_and(|m| {
                m.file_type().is_file()
                    && m.modified()
                        .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > older_than))
            });
            if old && std::fs::remove_file(&p).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// [`remove_stale_temps`] for a program's state folder, at most once per folder per
/// process and on a thread of its own (the start isn't held up), with
/// [`stale_temp_age`]. Called where a program opens its state folder.
pub fn remove_stale_temps_once(dir: &Path) {
    static DONE: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    {
        let mut done = DONE.lock().unwrap_or_else(|p| p.into_inner());
        if done.iter().any(|d| d == dir) {
            return;
        }
        done.push(dir.to_path_buf());
    }
    let dir = dir.to_path_buf();
    let _ = std::thread::Builder::new()
        .name("idn-stale-temps".into())
        .spawn(move || {
            remove_stale_temps(&dir, stale_temp_age());
        });
}

/// The file at `path` synced to the disk (its bytes and length).
pub fn sync_file(path: &Path) -> io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()
}

/// A folder's entries (a rename, a new or removed file) synced to the disk. (Windows
/// can't open a folder to sync it; NTFS logs them.)
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// The folder `path` is in synced, where it can be (not every share can sync a folder).
pub fn sync_folder_of(path: &Path) {
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        let _ = sync_dir(d);
    }
}

/// Whether `from` is on another disk than the folder `to` is, or will be made on: it is copied
/// there, not renamed. (Not known: `false`.)
#[cfg(unix)]
pub fn other_disk(from: &Path, to: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let there = to.ancestors().find_map(|p| std::fs::metadata(p).ok());
    match (std::fs::metadata(from), there) {
        (Ok(a), Some(b)) => a.dev() != b.dev(),
        _ => false,
    }
}

/// (By what their full paths begin with: a drive, or a server's share.)
#[cfg(not(unix))]
pub fn other_disk(from: &Path, to: &Path) -> bool {
    use std::path::Component;
    let disk = |p: &Path| {
        let full = p.ancestors().find_map(|p| p.canonicalize().ok())?;
        match full.components().next()? {
            Component::Prefix(d) => Some(d.as_os_str().to_ascii_lowercase()),
            _ => None,
        }
    };
    from.exists() && disk(from) != disk(to)
}

/// Whether what couldn't be renamed from `from` to `to` (`e`) is copied instead: only where a
/// rename can't be, on another disk. (Any refused rename was taken for one: a recording with
/// a file open in another program was copied whole, on its own disk.)
pub fn copied_instead(e: &io::Error, from: &Path, to: &Path) -> bool {
    use io::ErrorKind as K;
    matches!(e.kind(), K::CrossesDevices | K::Unsupported) || other_disk(from, to)
}

/// The finished file `part` put at `to`, in place of what is there: `part` synced, renamed,
/// and its folder synced, so that what is said to be done is still there after a power cut.
/// For a file too big to be given whole to [`write`]. An error leaves `part` where it is,
/// for the caller to remove or to go on with.
pub fn put_in_place(part: &Path, to: &Path) -> io::Result<()> {
    sync_file(part)?;
    replace(part, to)?;
    sync_folder_of(to);
    Ok(())
}

/// [`put_in_place`] that never writes over anything: an `AlreadyExists` error when `to` is
/// there, also when it came to be there just now ([`move_aside`]'s way), both left as they are.
pub fn put_in_place_new(part: &Path, to: &Path) -> io::Result<()> {
    sync_file(part)?;
    if let Some(e) = move_aside(part, to, |p| std::fs::remove_file(p))? {
        // (`part` can't go: it would be the finished file under a second name, and what is
        // written into it next would change that one.)
        let _ = std::fs::remove_file(to);
        return Err(e);
    }
    sync_folder_of(to);
    Ok(())
}

fn put(path: &Path, data: &[u8], private: bool, sync: bool) -> io::Result<()> {
    // Unchanged: nothing to write (a short file read is far cheaper than a sync). Not for
    // a private file: written again, it is also made private again.
    if !private
        && std::fs::metadata(path).is_ok_and(|m| m.len() == data.len() as u64)
        && std::fs::read(path).is_ok_and(|old| old == data)
    {
        UNREAD.lock_ok().remove(path);
        return Ok(());
    }
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(d)?;
    }
    // A new temporary file of its own per write, made fresh (never an existing file, a
    // planted link or one with a wider mode) under a name not guessed in advance; one name
    // per folder let concurrent writes swap contents (server.key and server.crt once).
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW);
        if private {
            o.mode(0o600);
        }
    }
    #[cfg(not(unix))]
    let _ = private;
    let (tmp, mut f) = {
        let mut tries = 0;
        loop {
            let tmp = temp_name(path);
            match o.open(&tmp) {
                Ok(f) => break (tmp, f),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 16 => tries += 1,
                Err(e) => return Err(e),
            }
        }
    };
    let written = (|| {
        f.write_all(data)?;
        // On disk before it replaces the old file.
        if sync { f.sync_all() } else { Ok(()) }
    })();
    drop(f);
    if let Err(e) = written.and_then(|_| replace(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // The rename itself on disk too (the folder synced): a power cut right after could
    // otherwise bring back the old file, or none.
    if sync {
        sync_folder_of(path);
    }
    Ok(())
}

/// A folder a service account owns, worked in by a root helper (the update helper, the
/// virtual screens' one): that account could make the folder, or any file in it, a link
/// (symbolic or hard) to anywhere, and root would then read or write there. Opened
/// without following a link and checked; its files opened relative to it
/// (`openat`), never through a link, and new ones made fresh.
#[cfg(unix)]
pub struct OwnedDir {
    dir: std::fs::File,
    /// The folder's owner and group.
    pub owner: (u32, u32),
}

#[cfg(unix)]
impl OwnedDir {
    /// Opens `path` (not a link, a folder, not writable by everyone).
    pub fn open(path: &Path) -> io::Result<OwnedDir> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let m = dir.metadata()?;
        if !m.is_dir() || m.mode() & 0o002 != 0 {
            return Err(io::Error::other(format!(
                "{}: not a folder of the service's",
                path.display()
            )));
        }
        Ok(OwnedDir {
            dir,
            owner: (m.uid(), m.gid()),
        })
    }

    /// `name` as the system takes it: one file's name in the folder, never a path (one that
    /// climbs out would be opened, or removed, elsewhere).
    fn name(name: &str) -> io::Result<std::ffi::CString> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err(io::Error::other("a file's name in the folder"));
        }
        std::ffi::CString::new(name).map_err(io::Error::other)
    }

    fn at(&self, name: &str, flags: libc::c_int, mode: libc::mode_t) -> io::Result<std::fs::File> {
        use std::os::fd::{AsRawFd, FromRawFd};
        let c = Self::name(name)?;
        // SAFETY: our folder's descriptor and a NUL-ended name.
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                c.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor just opened, ours alone.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// Reads `name` (a plain file with one link, at most 1 MB).
    pub fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;
        let f = self.at(name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
        let m = f.metadata()?;
        if !m.is_file() || m.nlink() != 1 {
            return Err(io::Error::other(format!("{name}: not a plain file")));
        }
        let mut b = Vec::new();
        f.take(1 << 20).read_to_end(&mut b)?;
        Ok(b)
    }

    /// Writes `name` afresh (whatever was there, link or file, removed first; made new,
    /// `O_EXCL`), given to the folder's owner.
    pub fn write_new(&self, name: &str, data: &[u8]) -> io::Result<()> {
        self.remove(name);
        let mut f = self.at(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o640)?;
        f.write_all(data)?;
        std::os::unix::fs::fchown(&f, Some(self.owner.0), Some(self.owner.1))
    }

    /// Writes `name`, a plain file that is there, anew as `change` makes it of what it holds: a
    /// new file (mode 0600) given to the old one's owner and group, then renamed over it. An
    /// error, the owner that can't be set among them, leaves the old one as it was.
    pub fn rewrite(&self, name: &str, change: impl FnOnce(&[u8]) -> Vec<u8>) -> io::Result<()> {
        self.rewrite_given(name, change, |f, (user, group)| {
            std::os::unix::fs::fchown(f, Some(user), Some(group)).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("the new file can't be given to its owner (user {user}): {e}"),
                )
            })
        })
    }

    /// [`rewrite`](Self::rewrite), `give` giving the new file to the old one's owner and group.
    fn rewrite_given(
        &self,
        name: &str,
        change: impl FnOnce(&[u8]) -> Vec<u8>,
        give: impl FnOnce(&std::fs::File, (u32, u32)) -> io::Result<()>,
    ) -> io::Result<()> {
        use std::io::Read as _;
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::MetadataExt as _;
        let mut old = self.at(name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
        // (The owner of the very file read: what it holds is given to nobody else.)
        let m = old.metadata()?;
        if !m.is_file() {
            return Err(io::Error::other(format!("{name}: not a plain file")));
        }
        let mut b = Vec::new();
        old.read_to_end(&mut b)?;
        let data = change(&b);
        let tmp = temp_name(Path::new(name));
        let tmp = tmp.to_string_lossy();
        let mut f = self.at(&tmp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
        let done = (|| {
            f.write_all(&data)?;
            give(&f, (m.uid(), m.gid()))?;
            f.sync_all()?;
            let (from, to) = (Self::name(&tmp)?, Self::name(name)?);
            let dir = self.dir.as_raw_fd();
            // SAFETY: our folder's descriptor and two NUL-ended names.
            if unsafe { libc::renameat(dir, from.as_ptr(), dir, to.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })();
        if done.is_err() {
            self.remove(&tmp);
        } else {
            // (The rename itself on disk too.)
            let _ = self.dir.sync_all();
        }
        done
    }

    /// Appends to `name` (made if missing, then the folder owner's; never through a link,
    /// nor one with other links, nor waiting on a FIFO).
    pub fn append(&self, name: &str) -> io::Result<std::fs::File> {
        use std::os::unix::fs::MetadataExt;
        let f = self.at(
            name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_NONBLOCK,
            0o640,
        )?;
        let m = f.metadata()?;
        if !m.is_file() || m.nlink() != 1 {
            return Err(io::Error::other(format!("{name}: not a plain file")));
        }
        if m.uid() != self.owner.0 {
            std::os::unix::fs::fchown(&f, Some(self.owner.0), Some(self.owner.1))?;
        }
        Ok(f)
    }

    /// Removes `name` (the link itself, if one), if there. Nothing for what isn't a file's
    /// name in the folder.
    pub fn remove(&self, name: &str) {
        use std::os::fd::AsRawFd;
        if let Ok(c) = Self::name(name) {
            // SAFETY: our folder's descriptor and a NUL-ended name.
            unsafe { libc::unlinkat(self.dir.as_raw_fd(), c.as_ptr(), 0) };
        }
    }

    /// Makes it the working folder (for helpers that work in it by relative paths).
    pub fn enter(&self) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: a folder this process opened.
        if unsafe { libc::fchdir(self.dir.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Removes every link (and Windows junction) under `dir`, not what it leads to, and calls
/// `each` on `dir` and every folder under it before looking into it. Nothing is followed.
/// The error: a link that couldn't be removed, or a folder that couldn't be read.
#[cfg(any(windows, test))]
fn remove_links(dir: &Path, each: &dyn Fn(&Path)) -> io::Result<()> {
    let said = |p: &Path, e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", p.display()));
    let mut folders = vec![dir.to_owned()];
    while let Some(d) = folders.pop() {
        each(&d);
        for entry in std::fs::read_dir(&d).map_err(|e| said(&d, e))? {
            let p = entry.map_err(|e| said(&d, e))?.path();
            let kind = match std::fs::symlink_metadata(&p) {
                Ok(m) => m.file_type(),
                // (Gone since it was listed.)
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(said(&p, e)),
            };
            if kind.is_symlink() {
                // (A link to a folder is removed as a folder on Windows, a file's as a
                // file.)
                std::fs::remove_file(&p)
                    .or_else(|_| std::fs::remove_dir(&p))
                    .map_err(|e| said(&p, e))?;
                crate::err_line!("idn: {}: a link or junction, removed", p.display());
            } else if kind.is_dir() {
                folders.push(p);
            }
        }
    }
    Ok(())
}

/// Windows: `dir` (and all in it) made SYSTEM's and administrators' only — owner set to
/// SYSTEM first (a folder in ProgramData that a standard user made before stayed theirs,
/// and an owner can give itself access again), then the folder's access list replaced by
/// full control for SYSTEM and administrators, inherited by what is in it, and what is in
/// it set back to inheriting that. For folders that hold a machine's keys or programs
/// that run as SYSTEM. `Err` if the access list couldn't be set.
///
/// (The folder's list alone, not with `/T`: given to every file too, the folder-only
/// flags `(OI)(CI)` were refused on each file after its inherited entries were removed,
/// which left every file in the IDN Node's folder with none: SYSTEM itself was refused
/// its own key and log, and the service didn't start. Run
/// as SYSTEM, the owner, this also mends such files.)
///
/// Links and junctions in it are removed, never followed: each folder is closed to other
/// accounts before it is looked into, so none can be put there meanwhile. (`icacls /T` goes
/// through a junction: one a standard user had put in the folder before gave SYSTEM's
/// ownership and a reset list to whatever it led to.)
#[cfg(windows)]
pub fn lock_down_dir(dir: &Path) -> io::Result<()> {
    use crate::cmd::RunWithin as _;
    use std::process::{Command, Stdio};
    // (A whole tree may take minutes; one that hangs isn't waited for without an end.)
    const LIMIT: Duration = Duration::from_secs(600);
    let run = |target: &Path, args: &[&str]| {
        Command::new(crate::win::system_tool("icacls.exe"))
            .arg(target)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status_within(LIMIT)
            .is_ok_and(|s| s.success())
    };
    // Not through a link or junction (a standard user may make one in ProgramData before
    // the first install: the lock-down would then act on its target, a system folder or
    // one the user can swap out; Rust reports junctions as links).
    if std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(io::Error::other(format!(
            "{}: a link or junction, not a folder: not locked down (remove it, then install again)",
            dir.display()
        )));
    }
    // Closed first, then its links gone; only then what goes through the whole tree.
    let _ = only_system_and_administrators(dir);
    let _ = run(dir, &["/setowner", "*S-1-5-18", "/C", "/Q"]);
    remove_links(dir, &|d| {
        // (One whose list this account may not change yet: made SYSTEM's first.)
        if only_system_and_administrators(d).is_err() {
            let _ = run(d, &["/setowner", "*S-1-5-18", "/C", "/Q"]);
            let _ = only_system_and_administrators(d);
        }
    })?;
    let _ = run(dir, &["/setowner", "*S-1-5-18", "/T", "/C", "/Q"]);
    // The folder's list set whole (`icacls /grant:r` replaced only SYSTEM's and the
    // administrators' entries: a user's own from before stayed, full control of the
    // machine's key included).
    let set = only_system_and_administrators(dir).is_ok();
    // What is in it: its own entries dropped, the folder's inherited (an empty folder
    // has nothing to match: not an error).
    let _ = run(&dir.join("*"), &["/reset", "/T", "/C", "/Q"]);
    if set {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{}: couldn't make it SYSTEM's and administrators' only",
            dir.display()
        )))
    }
}

/// `dir`'s access list replaced whole: full control for SYSTEM and administrators,
/// inherited by what is in it, nothing inherited from above (`D:PAI(A;OICI;FA;;;SY)
/// (A;OICI;FA;;;BA)`).
#[cfg(windows)]
fn only_system_and_administrators(dir: &Path) -> io::Result<()> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
        SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };
    let wide = crate::win::wide_os;
    let sddl = wide(std::ffi::OsStr::new(
        "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
    ));
    let path = wide(dir.as_os_str());
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated; on success `sd` is a descriptor the system
    // allocated, freed with LocalFree below.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let (mut present, mut defaulted) = (0, 0);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `sd` is the valid descriptor made above; the out-pointers are ours.
    let ok = unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) } != 0
        && present != 0;
    let r = if ok {
        // SAFETY: `path` is NUL-terminated; `dacl` points into `sd`, alive until freed
        // below; no owner, group or SACL is passed (null: left as they are).
        let e = unsafe {
            SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            )
        };
        if e == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(e as i32))
        }
    } else {
        Err(io::Error::last_os_error())
    };
    // SAFETY: `sd` was allocated by the conversion above and isn't used after this.
    unsafe { LocalFree(sd as _) };
    r
}

/// A group's id by name (thread-safe: `getgrnam_r`, not getgrnam's shared buffer).
#[cfg(unix)]
pub fn group_id(name: &str) -> Option<u32> {
    let c = std::ffi::CString::new(name).ok()?;
    // SAFETY: group is integers and pointers; all zeros (nulls) is valid until getgrnam_r fills it.
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut out: *mut libc::group = std::ptr::null_mut();
    // SAFETY: buffers sized as given; `out` is null or points into `grp`.
    let r =
        unsafe { libc::getgrnam_r(c.as_ptr(), &mut grp, buf.as_mut_ptr(), buf.len(), &mut out) };
    (r == 0 && !out.is_null()).then_some(grp.gr_gid)
}

#[cfg(all(test, unix))]
mod owned_tests {
    use super::OwnedDir;

    #[test]
    fn links_in_the_folder_are_not_followed() {
        let d = std::env::temp_dir().join(format!("idn-owned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let outside = d.with_extension("outside");
        std::fs::write(&outside, b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, d.join("result.json")).unwrap();
        std::fs::hard_link(&outside, d.join("request.json")).unwrap();
        let o = OwnedDir::open(&d).unwrap();
        assert!(o.read("request.json").is_err(), "a hard link isn't read");
        o.write_new("result.json", b"{}").unwrap();
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"keep",
            "the link's target untouched"
        );
        assert_eq!(o.read("result.json").unwrap(), b"{}");
        assert!(o.read("../x").is_err());
        std::os::unix::fs::symlink("/", d.with_extension("link")).unwrap();
        assert!(
            OwnedDir::open(&d.with_extension("link")).is_err(),
            "the folder itself a link"
        );
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_file(d.with_extension("link"));
    }

    /// A file written anew is given to the old one's owner and group before it takes its
    /// place; one that can't be given leaves the old one, and nothing beside it.
    #[test]
    fn a_file_written_anew_keeps_its_owner() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let d = crate::testing::TempDir::new("owned-rewrite");
        let p = d.join("app.txt");
        std::fs::write(&p, b"one\ntwo\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let was = std::fs::metadata(&p).unwrap();
        let o = OwnedDir::open(&d).unwrap();
        let alone = || std::fs::read_dir(&*d).unwrap().count() == 1;

        let mut given = None;
        o.rewrite_given(
            "app.txt",
            |b| {
                assert_eq!(b, b"one\ntwo\n");
                b"two\n".to_vec()
            },
            |f, to| {
                let new = f.metadata()?;
                assert_ne!(new.ino(), was.ino(), "the new file is given, not the old");
                assert_eq!(std::fs::read(&p)?, b"one\ntwo\n", "not in its place yet");
                given = Some(to);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(given, Some((was.uid(), was.gid())));
        assert_eq!(std::fs::read(&p).unwrap(), b"two\n");
        assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o777, 0o600);
        assert!(alone());

        let no = |_: &std::fs::File, _: (u32, u32)| -> std::io::Result<()> {
            Err(std::io::ErrorKind::PermissionDenied.into())
        };
        let e = o.rewrite_given("app.txt", |_| Vec::new(), no).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&p).unwrap(), b"two\n");
        assert!(alone(), "nothing left beside it");

        // The caller's own, the real way: still the caller's.
        o.rewrite("app.txt", |b| [b, b"three\n"].concat()).unwrap();
        super::rewrite_private(&p, |b| [b, b"four\n"].concat()).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two\nthree\nfour\n");
        let now = std::fs::metadata(&p).unwrap();
        assert_eq!((now.uid(), now.gid()), (was.uid(), was.gid()));
        assert_eq!(now.mode() & 0o777, 0o600);
        // A link to a file elsewhere is not read.
        std::os::unix::fs::symlink(&p, d.join("link.txt")).unwrap();
        assert!(o.rewrite("link.txt", <[u8]>::to_vec).is_err());
    }

    /// A name that leads out of the folder is refused before anything is touched
    /// (`write_new` removed the file it named first).
    #[test]
    fn a_name_that_climbs_out_touches_nothing() {
        let d = crate::testing::TempDir::new("owned-climb");
        let (folder, beside) = (d.join("folder"), d.join("beside"));
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&beside, b"keep").unwrap();
        let o = OwnedDir::open(&folder).unwrap();
        for name in ["../beside", beside.to_str().unwrap()] {
            assert!(o.write_new(name, b"x").is_err(), "{name}");
            o.remove(name);
            assert_eq!(std::fs::read(&beside).unwrap(), b"keep", "{name}");
        }
        o.write_new("inside", b"x").unwrap();
        o.remove("inside");
        assert!(!folder.join("inside").exists());
    }
}

/// The folder each engine keeps its daily settings copies in (idn-node.md §N.42).
pub const SETTINGS_BACKUPS: &str = "settings-backups";

/// The date (UTC) of `secs` since 1970, as `YYYY-MM-DD`.
fn utc_date(secs: u64) -> String {
    let (y, m, d) = crate::epoch::civil_from_days((secs / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// [`daily_settings_copy`] of `dir` on a thread of its own, looked at every hour (and at
/// once), keeping 14 days. While the day has no copy yet (a program just installed, with
/// nothing set), every minute: its first settings are copied soon after they are made.
pub fn keep_daily_settings_copies(dir: PathBuf) {
    let _ = std::thread::Builder::new()
        .name("idn-settings-copy".into())
        .spawn(move || {
            loop {
                if let Err(e) = daily_settings_copy(&dir, 14) {
                    crate::log::log_or_stderr(&format!("settings copy in {}: {e}", dir.display()));
                }
                let today = dir
                    .join(SETTINGS_BACKUPS)
                    .join(utc_date(crate::epoch::now().as_secs()));
                let wait = if today.exists() { 3600 } else { 60 };
                std::thread::sleep(std::time::Duration::from_secs(wait));
            }
        });
}

/// The largest file a daily settings copy takes: a guard against a file that is no
/// setting, far over what a desk's snapshots come to. (It was 4 MB, which a desk's
/// snapshots pass, and they were left out without a word.)
const SETTINGS_FILE_MOST: u64 = 256 << 20;

/// An engine's settings copied once a day (idn-node.md §N.42, the per-machine settings
/// backup): its folder's top-level `.json` and `.txt` files (each up to 256 MB) into
/// `settings-backups/YYYY-MM-DD/` (UTC), readable by its own account only; the newest
/// `keep` days kept. Nothing when today's copy is there, or while `dir` isn't (a program
/// that has saved nothing yet; it was logged as an error every minute): the folder made,
/// or `None`. A file left out of a copy (too large, or it can't be read) is logged with
/// why.
pub fn daily_settings_copy(dir: &Path, keep: usize) -> io::Result<Option<PathBuf>> {
    /// What was said while no copy was made (that is tried again every minute).
    static SAID: crate::log::Troubles = crate::log::Troubles::new();
    let mut left_out = Vec::new();
    let made = settings_copy(dir, keep, SETTINGS_FILE_MOST, &mut left_out);
    let copied = matches!(made, Ok(Some(_)));
    for (file, why) in left_out {
        let file = file.display().to_string();
        if SAID.is_new(&file, &why) || copied {
            crate::log::log_or_stderr(&format!(
                "settings copy: {file} is NOT in today's copy: {why}"
            ));
        }
    }
    made
}

/// [`daily_settings_copy`] with files up to `most` bytes; those left out, and why, are
/// added to `left_out`.
fn settings_copy(
    dir: &Path,
    keep: usize,
    most: u64,
    left_out: &mut Vec<(PathBuf, String)>,
) -> io::Result<Option<PathBuf>> {
    let root = dir.join(SETTINGS_BACKUPS);
    let today = root.join(utc_date(crate::epoch::now().as_secs()));
    if today.exists() {
        return Ok(None);
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e == "json" || e == "txt")
                && std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file())
        })
        .filter(|p| match std::fs::metadata(p) {
            Ok(m) if m.len() > most => {
                left_out.push((p.clone(), format!("larger than {most} bytes")));
                false
            }
            _ => true,
        })
        .collect();
    if files.is_empty() {
        return Ok(None);
    }
    let part = root.join(format!(".{}.part", utc_date(crate::epoch::now().as_secs())));
    // A copy that failed on an earlier day left its working folder, private copies in it;
    // the day's name changed since, so every one goes, not only today's.
    if let Ok(rd) = std::fs::read_dir(&root) {
        for e in rd.flatten() {
            let n = e.file_name();
            if n.to_str()
                .is_some_and(|n| n.starts_with('.') && n.ends_with(".part"))
            {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    std::fs::create_dir_all(&part)?;
    // Its own account only (a switcher's destinations hold stream keys); the files
    // themselves are written private on every system.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
    }
    let copied = files
        .iter()
        .try_for_each(|p| match (p.file_name(), read_capped(p, most)) {
            (Some(name), Ok(b)) => write_private(&part.join(name), &b),
            // (Removed since the folder was listed: no setting any more.)
            (_, Err(e)) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            (_, Err(e)) => {
                left_out.push((p.clone(), e.to_string()));
                Ok(())
            }
            (None, _) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&part, &today));
    if let Err(e) = copied {
        // No half copy left behind (a full disk).
        let _ = std::fs::remove_dir_all(&part);
        return Err(e);
    }
    let mut days: Vec<PathBuf> = std::fs::read_dir(&root)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.len() == 10 && n.as_bytes()[4] == b'-' && n.as_bytes()[7] == b'-'
            })
        })
        .collect();
    days.sort();
    for old in days.iter().take(days.len().saturating_sub(keep.max(1))) {
        let _ = std::fs::remove_dir_all(old);
    }
    Ok(Some(today))
}

/// The folders a path must be in, resolved (symbolic links followed, `..` gone): the
/// ones that exist.
fn resolved_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots.iter().filter_map(|r| r.canonicalize().ok()).collect()
}

/// A regular file's bytes, refused when it has more than `max` (read at most `max` + 1:
/// a device or an endless file can't fill the memory) or is not a regular file (a FIFO
/// would block the reader).
pub fn read_capped(p: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    // (Looked at before opening too: opening a FIFO waits for a writer.)
    if !std::fs::metadata(p)?.is_file() {
        return Err(crate::err::invalid_input("not a file"));
    }
    let f = std::fs::File::open(p)?;
    if !f.metadata()?.is_file() {
        return Err(crate::err::invalid_input("not a file"));
    }
    let mut b = Vec::new();
    f.take(max + 1).read_to_end(&mut b)?;
    if b.len() as u64 > max {
        return Err(crate::err::invalid_input(format!(
            "larger than {max} bytes"
        )));
    }
    Ok(b)
}

/// Whether `p` is a Windows network or device path (`\\server\share`, `\\?\UNC\…`,
/// `\\.\…`). Never on other systems.
pub fn on_network(p: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        p.components().next(),
        Some(Component::Prefix(x)) if matches!(
            x.kind(),
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..)
        )
    )
}

/// Whether the network path `p` is on the share one of `roots` is on, by their text alone:
/// nothing is opened.
fn on_a_share_of(roots: &[PathBuf], p: &Path) -> bool {
    share_of(p).is_some_and(|s| roots.iter().any(|r| share_of(r).as_ref() == Some(&s)))
}

/// The computer and the share a Windows network path names (`\\server\share\…`, with `/`
/// too, or `\\?\UNC\server\share\…`), in lower case; `None`: it is no such path (a drive's,
/// a device's).
fn share_of(p: &Path) -> Option<(String, String)> {
    let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
    let rest = s
        .strip_prefix(r"\\?\unc\")
        .or_else(|| s.strip_prefix(r"\\").filter(|r| !r.starts_with(['?', '.'])))?;
    let mut parts = rest.split('\\');
    let (server, share) = (parts.next()?, parts.next()?);
    (!server.is_empty() && !share.is_empty()).then(|| (server.to_owned(), share.to_owned()))
}

/// `path` resolved (relative to `base` when relative; refused without one) and kept only
/// if it is inside one of `roots`. A Windows network path (`\\server\share`) is refused
/// unless a root is on that very share.
fn inside(roots: &[PathBuf], path: &Path, base: Option<&Path>) -> Option<PathBuf> {
    let p = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base?.join(path)
    };
    // Refused before anything touches it: opening a network path connects (and on
    // Windows offers the user's credentials) to that machine. (With one root on a share, a
    // path to any other computer was opened before it was found to be outside.)
    if on_network(&p) && !on_a_share_of(roots, &p) {
        return None;
    }
    let p = p.canonicalize().ok()?;
    resolved_roots(roots)
        .into_iter()
        .any(|r| p.starts_with(&r))
        .then_some(p)
}

/// Whether `at`, in the folder `base` by its name, is in it as it really is too: no link on
/// the way to it, in the part that is there now, leads out of `base`. The rest may be made
/// then. (A `base` that isn't there holds no link.)
pub fn stays_inside(base: &Path, at: &Path) -> bool {
    let Ok(real) = base.canonicalize() else {
        return base.symlink_metadata().is_err();
    };
    // (A link that leads nowhere is there, and can't be resolved: refused.)
    at.ancestors()
        .find(|up| up.symlink_metadata().is_ok())
        .and_then(|up| up.canonicalize().ok())
        .is_some_and(|up| up.starts_with(&real))
}

/// An existing file inside one of `roots` (a user-given source: media, a picture, a data
/// file): its resolved path, or `None` (not there, not a file, or outside — a symbolic
/// link out of the folders included). Relative paths are taken against `base`; with no
/// `base` they are refused.
pub fn file_inside(roots: &[PathBuf], path: &Path, base: Option<&Path>) -> Option<PathBuf> {
    inside(roots, path, base).filter(|p| p.is_file())
}

/// An existing folder inside one of `roots` (or one of them), as [`file_inside`].
pub fn dir_inside(roots: &[PathBuf], path: &Path, base: Option<&Path>) -> Option<PathBuf> {
    inside(roots, path, base).filter(|p| p.is_dir())
}

/// A file to be written (a recording) inside one of `roots`: its folder must exist there
/// and its name be a plain one (no `..`, no separators); the file itself may not exist
/// yet. Relative paths are taken against `base`.
pub fn new_file_inside(roots: &[PathBuf], path: &Path, base: Option<&Path>) -> Option<PathBuf> {
    let p = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base?.join(path)
    };
    let name = p.file_name()?.to_str()?;
    if name == "." || name == ".." || name.is_empty() {
        return None;
    }
    let dir = dir_inside(roots, p.parent()?, None)?;
    let out = dir.join(name);
    // `…/sub/.` names `sub` (a trailing `.` is dropped): a folder is not a file to write.
    if out.is_dir() {
        return None;
    }
    // An existing link at the name would write through it: kept only if it too ends
    // inside.
    if out.symlink_metadata().is_ok() && inside(roots, &out, None).is_none() {
        return None;
    }
    Some(out)
}

/// The most bytes [`safe_name`] takes: 255 is the limit of a name on Linux (bytes) and
/// on Windows (UTF-16 units, never more than the bytes), so a name under it fits on both.
pub const NAME_MAX: usize = 255;

/// Whether `name` can be one file or folder name, the same on every system: not empty,
/// at most [`NAME_MAX`] bytes, not hidden (no leading `.`, so neither `.` nor `..`), no
/// separator (`/`, `\`), no character Windows refuses (`<>:"|?*`, controls, NUL), no
/// trailing dot or space (Windows drops them: `a.` would be `a`, another file), and not a
/// Windows device name ([`windows_device`]: `con.txt` is the console there, not a file).
/// One rule for every name a person or a peer gives that becomes a file or a folder
/// (each program had its own, one let `x.` through).
/// A caller with a tighter limit (fewer characters, a narrower alphabet) checks that too.
pub fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && !name.starts_with('.')
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || r#"/\<>:"|?*"#.contains(c))
        && !windows_device(name.split('.').next().unwrap_or(name))
}

/// `name` made one [`safe_name`] takes, at most `most` bytes: what Windows refuses and the
/// separators each as `_`, no space before it, no dot or space after it, a device's name
/// with `_` before it (`_con.mp4`). `None` when nothing safe is left: an empty name, or a
/// hidden one, which the caller refuses or strips of its dots first.
pub fn to_safe_name(name: &str, most: usize) -> Option<String> {
    let mut bytes = 0;
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_control() || r#"/\<>:"|?*"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        // (Bytes, not characters: 200 characters of most scripts are past the 255 bytes a
        // name may have on Linux, and the write failed.)
        .take_while(|c| {
            bytes += c.len_utf8();
            bytes <= most
        })
        .collect();
    // (Dots and any spaces off the end together: one pass after the other could leave a
    // dot exposed, and the name was refused instead of cleaned.)
    let mut s = s
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_start()
        .to_owned();
    if windows_device(s.split('.').next().unwrap_or(&s)) {
        s.insert(0, '_');
    }
    safe_name(&s).then_some(s)
}

/// The file path `path` (a name, or `FOLDER/NAME.EXT` with `/` between folders) numbered:
/// "NAME (n).EXT", its ending kept; the path itself for an `n` below 2. A name that begins
/// with a dot and has no other is all stem: ".notes (2)".
pub fn numbered_name(path: &str, n: u32) -> String {
    if n < 2 {
        return path.to_owned();
    }
    let name = path.rfind('/').map_or(0, |at| at + 1);
    let end = match path[name..].rfind('.') {
        Some(at) if at > 0 => name + at,
        _ => path.len(),
    };
    let (stem, ext) = path.split_at(end);
    format!("{stem} ({n}){ext}")
}

/// The first of `path`, "NAME (2).EXT", "NAME (3).EXT"… ([`numbered_name`]) that isn't
/// `taken`: the one way a file comes in beside another of its name. Free only as `taken`
/// saw it; where two may ask at once, `taken` takes the name itself (makes the file).
pub fn free_name(path: &str, mut taken: impl FnMut(&str) -> bool) -> String {
    let mut n = 1;
    loop {
        let candidate = numbered_name(path, n);
        if !taken(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// A new, empty file made at `path`, or, where that name is taken (by a file or a folder), at
/// the first of its numbered names that is free ([`numbered_name`]): the path made. The name is
/// taken by making the file, so of two that ask at once each gets its own, and what was there
/// is never written over. An error: the folder takes no new file, or 10 000 names are taken.
pub fn take_new_file(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for n in 1..10_000 {
        let at = if n == 1 {
            path.to_path_buf()
        } else {
            path.with_file_name(numbered_name(&name, n))
        };
        let made = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&at);
        match made {
            Ok(_) => return Ok(at),
            // (A folder of that name, too: Windows says that otherwise.)
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists || at.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "every name like it is taken",
    ))
}

/// [`free_name`] for a folder's name, where a dot begins no ending: "9.30 service (2)".
pub fn free_folder_name(name: &str, mut taken: impl FnMut(&str) -> bool) -> String {
    let mut candidate = name.to_owned();
    let mut n = 2;
    while taken(&candidate) {
        candidate = format!("{name} ({n})");
        n += 1;
    }
    candidate
}

/// A new folder in `root` (made if missing) named `name`, or `name (2)`, `(3)`… when that
/// is there already or `taken`: made here, not only found free (another program may take
/// the name meanwhile).
pub fn new_folder(
    root: &Path,
    name: &str,
    mut taken: impl FnMut(&str) -> bool,
) -> io::Result<PathBuf> {
    std::fs::create_dir_all(root)?;
    let mut made = Ok(());
    let name = free_folder_name(name, |n| {
        if taken(n) {
            return true;
        }
        match std::fs::create_dir(root.join(n)) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => true,
            r => {
                made = r;
                false
            }
        }
    });
    made.map(|()| root.join(name))
}

/// Whether `stem` (a name before its first dot, any case) is a Windows device name:
/// `CON`, `PRN`, `AUX`, `NUL`, `COM0`–`COM9`, `LPT0`–`LPT9`, and the `COM¹`-style forms
/// with a superscript digit. Trailing spaces don't make it another name there (`nul .txt`).
pub fn windows_device(stem: &str) -> bool {
    let s = stem.trim_end_matches(' ').to_ascii_uppercase();
    if matches!(
        s.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) {
        return true;
    }
    let (Some(head), Some(last)) = (s.get(..3), s.get(3..)) else {
        return false;
    };
    matches!(head, "COM" | "LPT")
        && matches!(
            last,
            "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
}

#[cfg(test)]
mod tests;
