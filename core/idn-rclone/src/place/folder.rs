//! A folder as a place ([`FolderPlace`]), by IDN's own code: no rclone program is started
//! for it.
//!
//! What is put there lies as plain files under their paths, readable without IDN. A write
//! goes to a name ending in [`PARTIAL`] beside the file, is flushed to the disk, then takes
//! the file's name ([`super::write_whole`]): a reader sees the old file or the new one,
//! never part of one.
//!
//! Before every call the folder's mount (if it names one) is asked for
//! ([`Remote::mounted`]) and the folder itself must be there, so nothing lands on the disk
//! under a share that dropped and a share that dropped doesn't read as empty. A folder set
//! to be made (its `create`) is made at the first write instead, once its mount was found
//! mounted; until then a read finds nothing in it and makes nothing.
//!
//! A folder that names no mount may be on a share or a disk all the same, and the mount
//! point left behind when that is gone looks like an empty folder. So where the caller has
//! a folder for notes ([`FolderPlace::noted_in`]), the first write leaves a file
//! ([`MARKER`]) at the destination's top, and a note here says it was there and on which
//! device. Once noted, a folder without the file is refused as not mounted while it is
//! empty or on another device.

use super::{
    Entry, Found, PassedOver, Place, PutAs, Sent, Space, Trouble, beside, check_back, stopped,
    told, top_kept,
};
use crate::path::local;
use crate::walk::device_of;
use crate::{Remote, walk};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The file at the top of a folder destination that says its disk or share is attached
/// ([`FolderPlace::noted_in`]): in no listing.
pub const MARKER: &str = ".idn-place";

/// What [`MARKER`] says to whoever finds it.
const MARKER_TEXT: &str = "IDN keeps files in this folder. By this file it knows that the \
     disk or the share is attached: leave it here.\n";

/// How the name of a file begins that only tries a place out and is removed again: such a
/// write leaves no [`MARKER`].
const TRIAL: &str = ".idn-test.";

/// What a file's name ends in while it is being written into a folder, a random part before
/// it: such a one is never a file of a copy ([`super::on_its_way`]), and is removed by the
/// next copy when found left over.
pub const PARTIAL: &str = ".partial";

/// The bytes read and written at a time.
const CHUNK: usize = 256 * 1024;

/// A folder destination ([`Remote::Folder`]), or a folder in it that is a bucket.
#[derive(Debug, Clone)]
pub struct FolderPlace {
    remote: Remote,
    /// The destination's folder: its being there is asked for.
    base: PathBuf,
    /// The place's top: `base`, or the bucket's folder in it (made at the first write).
    root: PathBuf,
    /// `base` is made at the first write when it isn't there.
    create: bool,
    /// The note that [`MARKER`] was there; `None`: not looked for.
    note: Option<PathBuf>,
    /// The note is as it should be: not written again by this one.
    noted: Arc<AtomicBool>,
}

/// `e` with the path it is about in front; one the system refused is a refusal of the
/// place's ([`Trouble::Refused`]).
fn about(path: &Path, e: io::Error) -> io::Error {
    let text = format!("folder {}: {e}", path.display());
    if e.kind() == io::ErrorKind::PermissionDenied {
        told(Trouble::Refused, text)
    } else {
        super::reworded(e, text)
    }
}

/// Whether `e` says that no file is there (a folder of its path that is a file holds none).
fn not_there(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// The file `at` open for reading, and its size; `None` when there is none (or a folder is
/// there, which holds other files, not this one).
fn open(at: &Path) -> io::Result<Option<(File, u64)>> {
    // (Looked at first: some systems don't open a folder at all.)
    match fs::metadata(at) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Ok(None),
        Err(e) if not_there(&e) => return Ok(None),
        Err(e) => return Err(about(at, e)),
    }
    let f = match File::open(at) {
        Ok(f) => f,
        // (Removed meanwhile.)
        Err(e) if not_there(&e) => return Ok(None),
        Err(e) => return Err(about(at, e)),
    };
    let size = f.metadata().map_err(|e| about(at, e))?.len();
    Ok(Some((f, size)))
}

/// `name` with its plain letters in the other case.
fn other_case(name: &str) -> String {
    let other = |c: char| {
        if c.is_ascii_lowercase() {
            c.to_ascii_uppercase()
        } else {
            c.to_ascii_lowercase()
        }
    };
    name.chars().map(other).collect()
}

/// When something last came to the file `m` is of, in seconds since 1970: the newer of its
/// time and when the system last changed anything of it. A file written whole is given its
/// source's time, often an old one, just before it takes its name.
#[cfg(unix)]
pub(super) fn last_touched(m: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    walk::modified_of(m).max(u64::try_from(m.ctime()).unwrap_or(0))
}

/// When something last came to the file `m` is of, as far as the system tells, in seconds
/// since 1970: the newer of its time and when it was made.
#[cfg(not(unix))]
pub(super) fn last_touched(m: &fs::Metadata) -> u64 {
    let made = m.created().ok();
    let made = made.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    walk::modified_of(m).max(made.map_or(0, |d| d.as_secs()))
}

/// [`Read::read`], asked again when a signal broke it off.
fn read_some(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match f.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            r => return r,
        }
    }
}

/// What this machine's note says of a folder's [`MARKER`].
#[derive(Debug, PartialEq)]
enum Noted {
    /// There is no note: the folder wasn't used before.
    Never,
    /// The marked folder was on this device (`None`: not known).
    On(Option<u64>),
    /// There is one that can't be read now, or is damaged (`true`), and why.
    Unsure(bool, String),
}

impl FolderPlace {
    /// The folder `remote` names (a [`Remote::Folder`]; another kind is refused). Its
    /// settings are checked; nothing is reached.
    pub fn new(remote: &Remote) -> io::Result<FolderPlace> {
        let Remote::Folder { path, create, .. } = remote else {
            return Err(idn_common::err::invalid_input(format!(
                "a folder destination, not {} (reached through rclone)",
                remote.kind()
            )));
        };
        remote.check()?;
        Ok(FolderPlace {
            remote: remote.clone(),
            base: PathBuf::from(path),
            root: PathBuf::from(path),
            create: *create,
            note: None,
            noted: Arc::default(),
        })
    }

    /// It with notes of this machine's kept in `dir` (made when needed): a destination
    /// that names no mount is told from the empty folder its disk or share leaves behind,
    /// as this module's docs say.
    pub fn noted_in(mut self, dir: &Path) -> FolderPlace {
        if let Remote::Folder {
            path, mount: None, ..
        } = &self.remote
        {
            let name = idn_open_protocol::hash::sha256_hex(path.trim_end_matches('/').as_bytes());
            self.note = Some(dir.join("folders").join(format!("{name}.json")));
        }
        self
    }

    /// The folder `folder` (`IDN/site`; "" the top) in the folder `remote` names: that
    /// one's being there is asked for, and `folder` is made in it at the first write.
    pub fn under(remote: &Remote, folder: &str) -> io::Result<FolderPlace> {
        let mut p = FolderPlace::new(remote)?;
        let folder = folder.trim_matches('/');
        if !folder.is_empty() {
            p.root = local(&p.base, folder)?;
        }
        Ok(p)
    }

    /// The destination it was made from.
    pub fn remote(&self) -> &Remote {
        &self.remote
    }

    /// Whether it can be used now: the folder's mount (if it names one) mounted, and the
    /// folder there (unless it is made at the first write). Nothing is made.
    pub fn ready(&self) -> io::Result<()> {
        self.remote.mounted()?;
        match fs::metadata(&self.base) {
            Ok(m) if m.is_dir() => self.attached(Some(&m)),
            Ok(_) => Err(told(
                Trouble::BadPath,
                format!("folder {}: a file, not a folder", self.base.display()),
            )),
            // (Made only when the destination says so: a folder that is gone may be a
            // drive that was taken out, and what is under it then isn't the destination.)
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.create => self.attached(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(told(
                Trouble::NotThere,
                format!(
                    "folder {} isn't there (a share or a disk not attached?): nothing is written \
                     or read until it is",
                    self.base.display()
                ),
            )),
            Err(e) => Err(about(&self.base, e)),
        }
    }

    /// An error when the destination's folder (`there`; `None`: to be made) isn't the one
    /// noted before, but what its disk or share left behind.
    fn attached(&self, there: Option<&fs::Metadata>) -> io::Result<()> {
        if self.note.is_none() {
            return Ok(());
        }
        if let Some(m) = there {
            let marker = self.base.join(MARKER);
            match fs::symlink_metadata(&marker) {
                Ok(_) => {
                    self.note_down(m);
                    return Ok(());
                }
                Err(e) if not_there(&e) => {}
                Err(e) => return Err(about(&marker, e)),
            }
        }
        // (Never used before: a new, empty folder is as good as any.)
        let was = match self.device_noted() {
            Noted::Never => return Ok(()),
            Noted::On(was) => was,
            // (Taken for never used, a copy was begun anew on the disk below.)
            Noted::Unsure(_, why) => {
                return Err(told(
                    Trouble::NotMounted,
                    format!(
                        "folder {}: it was used before, but not marked now, and the note of which \
                         disk it was on can't be read ({why}): nothing is written or read (when it \
                         is the right one, put an empty file named {MARKER} there)",
                        self.base.display()
                    ),
                ));
            }
        };
        let now = match there {
            Some(m) => device_of(m),
            // (The one it would be made on.)
            None => self
                .base
                .ancestors()
                .skip(1)
                .find_map(|p| fs::metadata(p).ok())
                .and_then(|m| device_of(&m)),
        };
        let another = was.zip(now).is_some_and(|(a, b)| a != b);
        let empty = there.is_some()
            && fs::read_dir(&self.base)
                .map_err(|e| about(&self.base, e))?
                .next()
                .is_none();
        if !another && !empty {
            return Ok(());
        }
        Err(told(
            Trouble::NotMounted,
            format!(
                "folder {}: the disk or the share it was on isn't mounted: nothing is written or \
                 read until it is back (for a new, empty one in its place, put an empty file \
                 named {MARKER} there)",
                self.base.display()
            ),
        ))
    }

    /// The device the note says the marked folder was on.
    fn device_noted(&self) -> Noted {
        let Some(note) = &self.note else {
            return Noted::Never;
        };
        match idn_common::fsutil::load_json_readonly::<serde_json::Value>(note) {
            Ok(None) => Noted::Never,
            Ok(Some(v)) => Noted::On(v["device"].as_u64()),
            Err(e) => Noted::Unsure(e.kind() == io::ErrorKind::InvalidData, e.to_string()),
        }
    }

    /// Noted: the folder, `m`, has its [`MARKER`]. (Without the note the place works as it
    /// did before there was one.)
    fn note_down(&self, m: &fs::Metadata) {
        let Some(note) = &self.note else { return };
        if self.noted.swap(true, Ordering::Relaxed) {
            return;
        }
        match self.device_noted() {
            Noted::On(was) if was == device_of(m) => return,
            Noted::Unsure(true, why) => {
                idn_open_protocol::log::log(&format!(
                    "folder places: {}: {why}: set aside, written anew",
                    note.display()
                ));
                if idn_common::fsutil::copy_aside(note).is_err() {
                    return;
                }
            }
            // (Asked again at the next use.)
            Noted::Unsure(false, _) => return self.noted.store(false, Ordering::Relaxed),
            Noted::Never | Noted::On(_) => {}
        }
        let text = serde_json::json!({"folder": self.base.display().to_string(),
            "device": device_of(m)});
        let kept = note
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| idn_common::fsutil::write_atomic(note, text.to_string().as_bytes()));
        if let Err(e) = kept {
            idn_open_protocol::log::log(&format!("folder places: {}: {e}", note.display()));
        }
    }

    /// The folder marked as in use ([`MARKER`]), after the file at `path` was written.
    fn mark(&self, path: &str) {
        let marker = self.base.join(MARKER);
        if self.note.is_none() || path.starts_with(TRIAL) || fs::symlink_metadata(&marker).is_ok() {
            return;
        }
        let Ok(m) = fs::metadata(&self.base) else {
            return;
        };
        // (Its disk gone since it was looked for: never marked in its place.)
        match self.device_noted() {
            Noted::On(was) if was != device_of(&m) => return,
            Noted::Unsure(..) => return,
            Noted::Never | Noted::On(_) => {}
        }
        // (A folder that takes no such file is used without.)
        let made = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
            .and_then(|mut f| f.write_all(MARKER_TEXT.as_bytes()));
        if made.is_ok() {
            self.note_down(&m);
        }
    }

    /// The file at `path`, once the place is [`FolderPlace::ready`].
    fn at(&self, path: &str) -> io::Result<PathBuf> {
        let at = local(&self.root, path)?;
        self.ready()?;
        Ok(at)
    }

    /// [`FolderPlace::at`] for a folder: "" is the top.
    fn dir(&self, path: &str) -> io::Result<PathBuf> {
        match path.trim_matches('/') {
            "" => self.ready().map(|()| self.root.clone()),
            p => self.at(p),
        }
    }

    /// `at`, a place in the destination that is to be read, written or moved: refused when it,
    /// or a folder on the way to it from the destination's own, is a link. (A listing passes
    /// over the links it finds, but began in a folder that was one: whoever may write at the
    /// destination had files read that only this program may, and others written over.) The
    /// destination's own folder may be a link: it was named so.
    fn unlinked(&self, at: PathBuf) -> io::Result<PathBuf> {
        let way = at.strip_prefix(&self.base).unwrap_or(Path::new(""));
        let mut here = self.base.clone();
        for part in way.components() {
            here.push(part);
            match fs::symlink_metadata(&here) {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(told(
                        Trouble::BadPath,
                        format!("folder {}: a link: not followed", here.display()),
                    ));
                }
                Ok(_) => {}
                Err(e) if not_there(&e) => break,
                Err(e) => return Err(about(&here, e)),
            }
        }
        Ok(at)
    }

    /// `at`, a folder in the destination that is to be removed: refused when a folder above it
    /// is a link. (A link in its own place is removed itself, not what it leads to.)
    fn unlinked_above(&self, at: PathBuf) -> io::Result<PathBuf> {
        if let Some(above) = at.parent().filter(|p| p.starts_with(&self.base)) {
            self.unlinked(above.to_owned())?;
        }
        Ok(at)
    }

    /// The folder that is to hold `at`, already looked at ([`FolderPlace::unlinked`]), made
    /// when it is missing; looked at again after, as a link may have been put there meanwhile.
    fn make_above(&self, at: &Path) -> io::Result<()> {
        let Some(dir) = at.parent() else {
            return Ok(());
        };
        fs::create_dir_all(dir).map_err(|e| about(dir, e))?;
        self.unlinked(dir.to_owned()).map(drop)
    }

    /// The folders above `at` that are empty now removed, up to the top (kept).
    fn tidy_above(&self, at: &Path) {
        let mut dir = at.parent();
        while let Some(d) = dir {
            // (One not empty, or taken by a write meanwhile: left.)
            if d == self.root || !d.starts_with(&self.root) || fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
    }

    /// The file at `path` written whole from what `fill` writes into a new file.
    fn write(
        &self,
        path: &str,
        modified: Option<u64>,
        fill: &mut dyn FnMut(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        let to = self.unlinked(self.at(path)?)?;
        let temp = super::temp_for(&to, PARTIAL);
        super::write_whole(&to, &temp, modified, true, None, &mut |temp| {
            // (Again, with its folder made by now. Not by [`write_whole`]'s own look, which
            // resolves the whole path: some shares and drives refuse that.)
            self.unlinked(temp.to_owned())?;
            fill(&mut OpenOptions::new().write(true).create_new(true).open(temp)?)
        })
        .map_err(|e| {
            if e.kind() == io::ErrorKind::Interrupted {
                e
            } else {
                about(&to, e)
            }
        })?;
        self.mark(path);
        Ok(())
    }

    /// `body` put at `path`, whole or not at all.
    #[cfg(test)]
    pub fn put_bytes(&self, path: &str, body: &[u8]) -> io::Result<()> {
        self.write(path, None, &mut |out| out.write_all(body))
    }

    /// The file at `path`, whole (up to [`idn_s3::GET_MAX`]; a larger one is read in ranges);
    /// `None` when there is none.
    #[cfg(test)]
    pub fn get(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        let most = idn_s3::GET_MAX as u64;
        match self.read_range(path, 0, most)? {
            Some((_, size)) if size > most => Err(idn_common::err::invalid_data(format!(
                "folder: {path} is larger than one read gives ({} MiB): read it in ranges",
                most >> 20
            ))),
            got => Ok(got.map(|(b, _)| b)),
        }
    }
}

impl Place for FolderPlace {
    fn reach(&self, _folder: &str) -> io::Result<()> {
        self.ready()?;
        if self.create {
            fs::create_dir_all(&self.base).map_err(|e| about(&self.base, e))?;
            // (One made again: empty, it would be taken for a mount point.)
            if matches!(self.device_noted(), Noted::On(_)) {
                self.mark("");
            }
        }
        Ok(())
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        let top = self.unlinked(self.dir(dir)?)?;
        if fs::metadata(&top).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            return Ok(());
        }
        let mut odd = PassedOver::default();
        // (What `each` ended the walk with is given back as it is.)
        let mut ended = false;
        let at_top = top == self.base;
        let walked = walk::walk(&top, &|_| true, &mut |f| match f {
            walk::Found::File(e) if at_top && e.path == MARKER => Ok(()),
            walk::Found::File(e) => each(e).inspect_err(|_| ended = true),
            walk::Found::Odd(p) => {
                odd.note(&p);
                Ok(())
            }
            // (Not a list without it: it would be taken for a file that isn't there.)
            walk::Found::Unread(p, why) => Err(io::Error::other(format!(
                "folder {}: can't be read ({why})",
                top.join(p).display()
            ))),
        });
        odd.say(&top.display().to_string());
        walked.map_err(|e| {
            if !ended && e.kind() == io::ErrorKind::PermissionDenied {
                told(Trouble::Refused, format!("folder {e}"))
            } else {
                e
            }
        })
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let at = self.unlinked(self.dir(dir)?)?;
        let entries = match fs::read_dir(&at) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(about(&at, e)),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| about(&at, e))?;
            if entry.file_type().is_ok_and(|k| k.is_dir())
                && let Ok(name) = entry.file_name().into_string()
                && crate::path::is_safe(&name)
            {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        let at = self.unlinked(self.at(path)?)?;
        match fs::metadata(&at) {
            Ok(m) => Ok(m.is_file().then_some(m.len())),
            Err(e) if not_there(&e) => Ok(None),
            Err(e) => Err(about(&at, e)),
        }
    }

    fn put(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let mut src = File::open(from)?;
        let size = src.metadata()?.len();
        let mut buf = vec![0u8; CHUNK];
        self.write(path, with.modified, &mut |out| {
            let mut done = 0u64;
            loop {
                let n = read_some(&mut src, &mut buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
                done += n as u64;
                if !moved(done, size.max(done)) {
                    return Err(stopped());
                }
            }
            if done == 0 {
                moved(0, 0);
            }
            Ok(())
        })
    }

    /// (The old file is given its second name first, a hard link, and the new one takes the
    /// first in one step: there is a file at `path` throughout. By moves where the folder's
    /// system has no such links.)
    fn replace(
        &self,
        path: &str,
        keep: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let at = self.unlinked(self.at(path)?)?;
        let kept = self.unlinked(self.at(keep)?)?;
        self.make_above(&kept)?;
        if fs::hard_link(&at, &kept).is_err() {
            self.tidy_above(&kept);
            return super::replace_by_moves(self, path, keep, from, with, moved);
        }
        self.put(path, from, with, moved).inspect_err(|_| {
            let _ = self.remove(keep);
        })
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let a = self.unlinked(self.at(from)?)?;
        let b = self.unlinked(self.at(to)?)?;
        // (Nothing to move: no folder made for it.)
        fs::symlink_metadata(&a).map_err(|e| about(&a, e))?;
        self.make_above(&b)?;
        fs::rename(&a, &b).map_err(|e| about(&a, e))?;
        self.tidy_above(&a);
        Ok(())
    }

    /// (In one step, unless a folder is at `to` already.)
    fn rename_folder(
        &self,
        from: &str,
        to: &str,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        let a = self.unlinked(self.at(from)?)?;
        let b = self.unlinked(self.at(to)?)?;
        if stop() {
            return Err(stopped());
        }
        if !a.is_dir() || fs::symlink_metadata(&b).is_ok() {
            return super::folder_by_files(self, from, to, stop);
        }
        self.make_above(&b)?;
        fs::rename(&a, &b).map_err(|e| about(&a, e))
    }

    fn renames_folders(&self) -> bool {
        true
    }

    /// (The folders it leaves empty go with it, up to the top.)
    fn remove(&self, path: &str) -> io::Result<()> {
        if self.size(path)?.is_none() {
            return Ok(());
        }
        let at = self.at(path)?;
        match fs::remove_file(&at) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(about(&at, e)),
        }
        self.tidy_above(&at);
        Ok(())
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        if dir.trim_matches('/').is_empty() {
            return Err(top_kept());
        }
        let at = self.unlinked_above(self.dir(dir)?)?;
        match fs::remove_dir_all(&at) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(about(&at, e)),
        }
    }

    fn remove_all_unless(&self, dir: &str, stop: &dyn Fn() -> bool) -> io::Result<()> {
        if dir.trim_matches('/').is_empty() {
            return Err(top_kept());
        }
        let at = self.unlinked_above(self.dir(dir)?)?;
        // (A link in the folder's place goes, not what it leads to.)
        if fs::symlink_metadata(&at).is_ok_and(|m| m.is_symlink()) {
            return self.remove_all(dir);
        }
        remove_tree(&at, stop)
    }

    /// (Files half written, any machine's: a write that goes on changes its file's time, and
    /// one that is being finished was changed just now, whatever time it was given
    /// ([`last_touched`]).)
    fn clear_unfinished(
        &self,
        dir: &str,
        before: u64,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<usize> {
        let mut old = Vec::new();
        self.files(dir, &mut |e| {
            if stop() {
                return Err(stopped());
            }
            if e.modified < before && super::on_its_way(&e.path) {
                old.push(e.path);
            }
            Ok(())
        })?;
        let mut cleared = 0;
        for path in &old {
            if stop() {
                return Err(stopped());
            }
            let path = crate::path::join(dir, path);
            // (Its place empty: whole, and maybe the only copy.)
            if let Some(file) = super::replaced_by(&path)
                && self.size(file)?.is_none()
            {
                continue;
            }
            let at = self.at(&path)?;
            match fs::symlink_metadata(&at) {
                Ok(m) if last_touched(&m) < before => {}
                Ok(_) => continue,
                // (It got its name meanwhile.)
                Err(e) if not_there(&e) => continue,
                Err(e) => return Err(about(&at, e)),
            }
            self.remove(&path)?;
            cleared += 1;
        }
        Ok(cleared)
    }

    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let at = self.unlinked(self.at(path)?)?;
        let Some((mut f, _)) = open(&at)? else {
            return Ok(None);
        };
        let mut buf = vec![0u8; CHUNK];
        let mut done = 0u64;
        loop {
            let n = read_some(&mut f, &mut buf).map_err(|e| about(&at, e))?;
            if n == 0 {
                return Ok(Some(done));
            }
            sink(&buf[..n])?;
            done += n as u64;
        }
    }

    /// (Read back: it keeps no hash.)
    fn check_kept(
        &self,
        path: &str,
        sent: &Sent<'_>,
        read: &mut dyn FnMut(u64) -> bool,
    ) -> io::Result<Found> {
        check_back(self, path, sent, read)
    }

    fn keeps_times(&self) -> bool {
        true
    }

    /// (Seen by asking for the first name at its top that has a letter in the other case:
    /// nothing is written. With none there, there is no copy to tell names apart in.)
    fn ignores_case(&self) -> bool {
        let Ok(entries) = self
            .dir("")
            .and_then(|d| fs::read_dir(&d).map_err(|e| about(&d, e)))
        else {
            return false;
        };
        let names: BTreeSet<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names
            .iter()
            .map(|n| other_case(n))
            .find(|n| !names.contains(n))
            .is_some_and(|n| fs::symlink_metadata(self.root.join(n)).is_ok())
    }

    /// (Its disk's; of a folder still to be made, the disk it will be on.)
    fn space(&self) -> io::Result<Option<Space>> {
        self.ready()?;
        let there = self.root.ancestors().find(|p| p.is_dir());
        Ok(there
            .and_then(idn_open_protocol::diag::free_space)
            .map(|(free, total)| Space {
                used: Some(total.saturating_sub(free)),
                free: Some(free),
                total: Some(total),
            }))
    }

    fn read_range(&self, path: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        let at = self.unlinked(self.at(path)?)?;
        let Some((mut f, size)) = open(&at)? else {
            return Ok(None);
        };
        let len = len.min(idn_s3::GET_MAX as u64);
        if len == 0 || start >= size {
            return Ok(Some((Vec::new(), size)));
        }
        let n = len.min(size - start);
        let mut out = Vec::with_capacity(n as usize);
        f.seek(SeekFrom::Start(start))
            .and_then(|_| f.take(n).read_to_end(&mut out))
            .map_err(|e| about(&at, e))?;
        Ok(Some((out, size)))
    }

    /// (A `.part` an earlier try left is carried on from where it stopped.)
    fn fetch(
        &self,
        path: &str,
        to: &Path,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        let at = self.unlinked(self.at(path)?)?;
        let Some((mut from, size)) = open(&at)? else {
            return Ok(false);
        };
        let part = beside(to, ".part")?;
        let mut out = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&part)?;
        let mut done = out.metadata()?.len();
        if done > size {
            out.set_len(0)?;
            done = 0;
        }
        out.seek(SeekFrom::Start(done))?;
        from.seek(SeekFrom::Start(done))
            .map_err(|e| about(&at, e))?;
        let mut buf = vec![0u8; CHUNK];
        while done < size {
            let want = ((size - done) as usize).min(CHUNK);
            let n = read_some(&mut from, &mut buf[..want]).map_err(|e| about(&at, e))?;
            if n == 0 {
                // (Made shorter meanwhile: what was copied is of another file.)
                drop(out);
                let _ = fs::remove_file(&part);
                return Err(io::Error::other(
                    "folder: the file changed while it was copied",
                ));
            }
            out.write_all(&buf[..n])?;
            done += n as u64;
            if !moved(done, size) {
                // (Kept, to carry on from.)
                out.sync_data()?;
                return Err(stopped());
            }
        }
        if size == 0 {
            moved(0, 0);
        }
        out.sync_all()?;
        drop(out);
        fs::rename(&part, to)?;
        Ok(true)
    }
}

/// The folder `at` and all in it removed, file by file, given up when `stop` says so (the
/// error is [`stopped`]'s). Links are removed, not followed; what is gone already is no
/// error.
fn remove_tree(at: &Path, stop: &dyn Fn() -> bool) -> io::Result<()> {
    let gone = |r: io::Result<()>, at: &Path| match r {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(about(at, e)),
        _ => Ok(()),
    };
    let list = match fs::read_dir(at) {
        Ok(list) => list,
        Err(e) => return gone(Err(e), at),
    };
    for e in list {
        if stop() {
            return Err(stopped());
        }
        let e = e.map_err(|e| about(at, e))?;
        let path = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            remove_tree(&path, stop)?;
            continue;
        }
        // (A link to a folder is removed as a folder on Windows.)
        let link = e.file_type().is_ok_and(|t| t.is_symlink());
        match fs::remove_file(&path) {
            Err(_) if link && cfg!(windows) => gone(fs::remove_dir(&path), &path)?,
            r => gone(r, &path)?,
        }
    }
    gone(fs::remove_dir(at), at)
}

#[cfg(test)]
mod tests {
    use super::super::trouble;
    use super::*;
    use idn_common::testing::TempDir;

    #[test]
    fn files_left_half_written_go_once_old_enough() {
        let d = TempDir::new("place-folder-unfinished");
        let p = FolderPlace::new(&remote(d.path(), None, false)).unwrap();
        let put = |rel: &str, modified: u64| {
            let at = d.join(rel);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(&at, b"ha").unwrap();
            let f = File::options().write(true).open(&at).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(modified))
                .unwrap();
        };
        let (old, young) = ("in/a/x.mov.0123abcd.partial", "in/a/y.mov.0123abcd.partial");
        // (One of another folder, one that isn't a name of ours, and a whole file.)
        let others = [
            "out/x.mov.0123abcd.partial",
            "in/a/own.partial",
            "in/a/x.mov",
        ];
        let now = idn_common::epoch::secs();
        // (Every file here was made just now: old enough an hour from now.)
        let later = now + 3_600;
        put(old, 1_000);
        put(young, later + 3_600);
        for o in others {
            put(o, 1_000);
        }
        // One given its source's old time, and about to get its name: not left behind.
        assert_eq!(p.clear_unfinished("in", now - 60, &|| false).unwrap(), 0);
        assert!(d.join(old).exists());
        let e = p.clear_unfinished("in", later, &|| true).unwrap_err();
        assert_eq!(trouble(&e), Trouble::Stopped);
        assert!(d.join(old).exists());
        assert_eq!(p.clear_unfinished("in", later, &|| false).unwrap(), 1);
        assert!(!d.join(old).exists() && d.join(young).exists());
        for o in others {
            assert!(d.join(o).exists(), "{o}");
        }
        assert_eq!(p.clear_unfinished("none", later, &|| false).unwrap(), 0);
    }

    #[test]
    fn one_left_by_a_replacement_goes_only_with_a_file_in_its_place() {
        let d = TempDir::new("place-folder-unfinished-new");
        let p = FolderPlace::new(&remote(d.path(), None, false)).unwrap();
        let (beside, only) = (
            "in/x.mov.0123abcd.new.partial",
            "in/y.mov.0123abcd.new.partial",
        );
        for path in ["in/x.mov", beside, only] {
            p.put_bytes(path, b"ha").unwrap();
        }
        let later = idn_common::epoch::secs() + 3_600;
        assert_eq!(p.clear_unfinished("in", later, &|| false).unwrap(), 1);
        assert_eq!(files(&p, "in").unwrap(), ["x.mov", &only[3..]]);
    }

    #[test]
    fn a_folder_is_moved_whole_and_never_over_files_that_are_there() {
        let d = TempDir::new("place-folder-rename-folder");
        let p = FolderPlace::new(&remote(d.path(), None, false)).unwrap();
        for path in ["in/a/1", "in/a/b/2", "in/c/1"] {
            p.put_bytes(path, path.as_bytes()).unwrap();
        }
        let between = "in/a.0123abcd.new.partial";
        let e = p.rename_folder("in/a", between, &mut || true).unwrap_err();
        assert_eq!(trouble(&e), Trouble::Stopped);
        p.rename_folder("in/a", between, &mut || false).unwrap();
        assert!(!d.join("in/a").exists());
        // Its name free: never removed, however old.
        let later = idn_common::epoch::secs() + 3_600;
        assert_eq!(p.clear_unfinished("in", later, &|| false).unwrap(), 0);
        assert!(d.join(between).join("b/2").exists());
        // Into one that is there: what that one has stays, and so does the other of its name.
        p.rename_folder(between, "in/c", &mut || false).unwrap();
        assert_eq!(p.get("in/c/1").unwrap().unwrap(), b"in/c/1");
        assert_eq!(p.get("in/c/b/2").unwrap().unwrap(), b"in/a/b/2");
        assert_eq!(files(&p, between).unwrap(), ["1"]);
        // One that isn't there: nothing to move, nothing made.
        p.rename_folder("in/none", "in/new", &mut || false).unwrap();
        assert!(!d.join("in/new").exists());
    }

    #[test]
    fn whether_a_folder_tells_letters_case_apart_is_seen_without_a_write() {
        assert_eq!(other_case("Song-1.Wav"), "sONG-1.wAV");
        let d = TempDir::new("place-folder-case");
        let p = FolderPlace::new(&remote(d.path(), None, false)).unwrap();
        assert!(!p.ignores_case(), "nothing there");
        fs::write(d.join("probe"), b"").unwrap();
        let ignores = d.join("PROBE").exists();
        assert_eq!(p.ignores_case(), ignores);
        assert_eq!(files(&p, "").unwrap(), ["probe"]);
        // Both there: two files, no sign of one.
        if !ignores {
            fs::write(d.join("PROBE"), b"").unwrap();
            assert!(!p.ignores_case());
        }
    }

    fn remote(path: &Path, mount: Option<&Path>, create: bool) -> Remote {
        Remote::Folder {
            path: path.display().to_string(),
            mount: mount.map(|m| m.display().to_string()),
            create,
        }
    }

    /// The bucket `voice` in the folder `dest` of `base`.
    fn bucket(base: &TempDir) -> FolderPlace {
        let root = base.join("dest");
        fs::create_dir_all(&root).unwrap();
        FolderPlace::under(&remote(&root, None, false), "voice").unwrap()
    }

    /// A file is what was put there by its bytes read back; one changed, cut short or gone
    /// isn't, and a stop ends the reading.
    #[test]
    fn a_file_is_read_back_and_compared() {
        let base = TempDir::new("place-folder-check");
        let s = bucket(&base);
        let from = base.join("from");
        fs::write(&from, b"abc").unwrap();
        let sha256 = idn_open_protocol::hash::sha256_hex(b"abc");
        let sent = Sent {
            from: &from,
            size: 3,
            sha256: &sha256,
        };
        let check = |go_on: bool| s.check_kept("a/b", &sent, &mut |_| go_on);
        assert_eq!(check(true).unwrap(), Found::NotThere);
        put(&s, "a/b", &from).unwrap();
        assert_eq!(check(true).unwrap(), Found::Same("sha256".into()));
        assert_eq!(check(false).unwrap_err().kind(), io::ErrorKind::Interrupted);
        for other in [&b"abd"[..], b"ab"] {
            s.put_bytes("a/b", other).unwrap();
            assert_eq!(check(true).unwrap(), Found::Differs);
        }
    }

    fn put(p: &FolderPlace, path: &str, from: &Path) -> io::Result<()> {
        p.put(path, from, PutAs::default(), &mut |_, _| true)
    }

    fn files(p: &dyn Place, dir: &str) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        p.files(dir, &mut |e| {
            out.push(e.path);
            Ok(())
        })?;
        out.sort();
        Ok(out)
    }

    #[test]
    fn files_lie_plain_under_the_bucket_and_read_back() {
        let base = TempDir::new("place-folder-round");
        let s = bucket(&base);
        assert_eq!(s.get("a/b/c.opus").unwrap(), None);
        assert_eq!(s.size("a/b/c.opus").unwrap(), None);
        s.put_bytes("a/b/c.opus", b"OggS-bytes").unwrap();
        assert_eq!(
            fs::read(base.join("dest/voice/a/b/c.opus")).unwrap(),
            b"OggS-bytes"
        );
        assert_eq!(s.get("a/b/c.opus").unwrap().unwrap(), b"OggS-bytes");
        assert_eq!(s.size("a/b/c.opus").unwrap(), Some(10));
        // A file, in and out, by a copy with its progress; its time kept when it is given.
        let src = base.join("src.bin");
        let bytes: Vec<u8> = (0..(3 * CHUNK + 17)).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &bytes).unwrap();
        let mut calls = Vec::new();
        let with = PutAs {
            modified: Some(2_000),
            ..Default::default()
        };
        s.put("big/one.bin", &src, with, &mut |d, t| {
            calls.push((d, t));
            true
        })
        .unwrap();
        let whole = bytes.len() as u64;
        assert!(calls.len() >= 4, "{calls:?}");
        assert_eq!(calls.last().copied(), Some((whole, whole)));
        let mut listed = Vec::new();
        s.files("big", &mut |e| {
            listed.push(e);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            listed,
            [Entry {
                path: "one.bin".into(),
                size: whole,
                modified: 2_000
            }]
        );
        let back = base.join("back.bin");
        assert!(s.fetch("big/one.bin", &back, &mut |_, _| true).unwrap());
        assert_eq!(fs::read(&back).unwrap(), bytes);
        assert!(!s.fetch("big/none.bin", &back, &mut |_, _| true).unwrap());
        assert!(!base.join("back.bin.part").exists());
        let mut n = 0;
        assert_eq!(
            s.read("big/one.bin", &mut |b| {
                n += b.len();
                Ok(())
            })
            .unwrap(),
            Some(whole)
        );
        assert_eq!(n as u64, whole);
        // Nothing but them: no name of a file on its way.
        assert_eq!(files(&s, "").unwrap(), ["a/b/c.opus", "big/one.bin"]);
        assert_eq!(s.folders("").unwrap(), ["a", "big"]);
        assert!(s.folders("none").unwrap().is_empty() && files(&s, "none").unwrap().is_empty());
        // An empty one, told of once.
        fs::write(&src, b"").unwrap();
        let mut told = 0;
        s.put("empty", &src, PutAs::default(), &mut |_, _| {
            told += 1;
            true
        })
        .unwrap();
        assert_eq!((s.size("empty").unwrap(), told), (Some(0), 1));
    }

    #[test]
    fn ranges_read_as_a_store_answers_them() {
        let base = TempDir::new("place-folder-range");
        let s = bucket(&base);
        let bytes: Vec<u8> = (0..1000u32).map(|i| (i % 256) as u8).collect();
        s.put_bytes("r/x", &bytes).unwrap();
        let range = |start, len| s.read_range("r/x", start, len).unwrap();
        assert_eq!(range(100, 50), Some((bytes[100..150].to_vec(), 1000)));
        assert_eq!(range(990, 50), Some((bytes[990..].to_vec(), 1000)));
        assert_eq!(range(1000, 10), Some((Vec::new(), 1000)));
        assert_eq!(range(5000, 10), Some((Vec::new(), 1000)));
        assert_eq!(range(0, 0), Some((Vec::new(), 1000)));
        assert_eq!(s.read_range("r/none", 0, 10).unwrap(), None);
        // (A folder is no file.)
        assert_eq!(s.read_range("r", 0, 10).unwrap(), None);
        assert_eq!(s.get("r").unwrap(), None);
        assert_eq!(s.size("r").unwrap(), None);
        // (Nor is anything under a file.)
        assert_eq!(s.get("r/x/y").unwrap(), None);
        // A fetch carried on after what an earlier try left.
        let to = base.join("got.bin");
        fs::write(base.join("got.bin.part"), &bytes[..400]).unwrap();
        let mut first = None;
        assert!(
            s.fetch("r/x", &to, &mut |d, _| {
                first.get_or_insert(d);
                true
            })
            .unwrap()
        );
        assert_eq!(fs::read(&to).unwrap(), bytes);
        assert_eq!(first, Some(1000), "only the rest copied");
        // Stopped: the part kept for the next try, nothing at the file's name.
        let to2 = base.join("stopped.bin");
        let e = s.fetch("r/x", &to2, &mut |_, _| false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(!to2.exists());
        assert_eq!(fs::read(base.join("stopped.bin.part")).unwrap(), bytes);
    }

    #[test]
    fn an_overwrite_is_whole_or_nothing() {
        let base = TempDir::new("place-folder-atomic");
        let s = bucket(&base);
        let old = vec![1u8; CHUNK + 5];
        s.put_bytes("k/clip", &old).unwrap();
        let src = base.join("new.bin");
        let new = vec![2u8; 3 * CHUNK];
        fs::write(&src, &new).unwrap();
        // While the new bytes are written, the old file is what a reader gets, and what is
        // written has a name of its own.
        let reader = s.clone();
        s.put("k/clip", &src, PutAs::default(), &mut |_, _| {
            assert_eq!(reader.get("k/clip").unwrap().unwrap(), old);
            let there = files(&reader, "k").unwrap();
            assert!(there.len() == 2 && there[1].ends_with(PARTIAL), "{there:?}");
            true
        })
        .unwrap();
        assert_eq!(s.get("k/clip").unwrap().unwrap(), new);
        // A copy stopped part way: the file as it was, nothing left beside it.
        let mut n = 0;
        let e = s
            .put("k/clip", &src, PutAs::default(), &mut |_, _| {
                n += 1;
                n < 2
            })
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert_eq!(s.get("k/clip").unwrap().unwrap(), new);
        assert_eq!(files(&s, "").unwrap(), ["k/clip"]);
    }

    #[test]
    fn a_file_replaced_is_kept_and_its_place_never_empty() {
        let base = TempDir::new("place-folder-replace");
        let s = bucket(&base);
        s.put_bytes("k/clip", b"old").unwrap();
        let src = base.join("new.bin");
        fs::write(&src, b"newer").unwrap();
        let with = PutAs::default();
        // Stopped: as it was, nothing kept.
        let e = s
            .replace("k/clip", "gone/1/clip", &src, with, &mut |_, _| false)
            .unwrap_err();
        assert_eq!(trouble(&e), Trouble::Stopped);
        assert_eq!(files(&s, "").unwrap(), ["k/clip"]);
        assert_eq!(s.folders("").unwrap(), ["k"]);
        assert_eq!(s.get("k/clip").unwrap().unwrap(), b"old");
        // The old one is there until the new one is.
        s.replace("k/clip", "gone/1/clip", &src, with, &mut |_, _| {
            assert_eq!(s.get("k/clip").unwrap().unwrap(), b"old");
            true
        })
        .unwrap();
        // By moves, as where there are no hard links.
        fs::write(&src, b"newest").unwrap();
        super::super::replace_by_moves(&s, "k/clip", "gone/2/clip", &src, with, &mut |_, _| {
            assert_eq!(s.get("k/clip").unwrap().unwrap(), b"newer");
            true
        })
        .unwrap();
        for (path, body) in [
            ("k/clip", &b"newest"[..]),
            ("gone/1/clip", b"old"),
            ("gone/2/clip", b"newer"),
        ] {
            assert_eq!(s.get(path).unwrap().unwrap(), body, "{path}");
        }
        assert_eq!(files(&s, "").unwrap().len(), 3);
    }

    #[test]
    fn moves_and_removals_take_the_emptied_folders_up_to_the_top() {
        let base = TempDir::new("place-folder-remove");
        let s = bucket(&base);
        s.put_bytes("site/2026/a/one.opus", b"1").unwrap();
        s.put_bytes("site/2026/b/two.opus", b"2").unwrap();
        s.remove("site/2026/a/one.opus").unwrap();
        assert!(!base.join("dest/voice/site/2026/a").exists());
        assert!(base.join("dest/voice/site/2026/b/two.opus").exists());
        s.rename("site/2026/b/two.opus", "kept/two.opus").unwrap();
        assert!(!base.join("dest/voice/site").exists());
        assert_eq!(files(&s, "").unwrap(), ["kept/two.opus"]);
        // Over one there; one that isn't there can't be moved, and nothing is made for it.
        s.put_bytes("other", b"3").unwrap();
        s.rename("other", "kept/two.opus").unwrap();
        assert_eq!(s.get("kept/two.opus").unwrap().unwrap(), b"3");
        let e = s.rename("none", "new/place").unwrap_err();
        assert_eq!(trouble(&e), Trouble::NotThere);
        assert!(!base.join("dest/voice/new").exists());
        s.remove("kept/two.opus").unwrap();
        assert!(base.join("dest/voice").is_dir(), "the bucket kept");
        // One already gone, and a folder named as a file: no error, nothing removed.
        s.remove("kept/two.opus").unwrap();
        s.put_bytes("x/y", b"y").unwrap();
        s.remove("x").unwrap();
        assert_eq!(s.get("x/y").unwrap().unwrap(), b"y");
        // A folder whole; never the top.
        s.remove_all("x").unwrap();
        s.remove_all("x").unwrap();
        assert!(files(&s, "").unwrap().is_empty());
        for top in ["", "/"] {
            assert_eq!(trouble(&s.remove_all(top).unwrap_err()), Trouble::BadPath);
        }
    }

    #[test]
    fn paths_that_leave_the_folder_are_refused() {
        let base = TempDir::new("place-folder-paths");
        let s = bucket(&base);
        s.put_bytes("a", b"a").unwrap();
        for bad in [
            "",
            "/abs",
            "a//b",
            "a/",
            "./a",
            "a/./b",
            "../x",
            "a/../../x",
            "a\\b",
            "a\0b",
            "..",
        ] {
            let refused = |e: io::Error| trouble(&e) == Trouble::BadPath;
            assert!(refused(s.put_bytes(bad, b"x").unwrap_err()), "{bad:?}");
            assert!(refused(s.size(bad).unwrap_err()), "{bad:?}");
            assert!(refused(s.remove(bad).unwrap_err()), "{bad:?}");
            assert!(refused(s.rename("a", bad).unwrap_err()), "{bad:?}");
        }
        assert!(files(&s, "a/../..").is_err() && s.folders("../dest").is_err());
        assert!(!base.join("x").exists());
        // Its folder stays inside; only a folder destination is taken.
        let r = remote(&base.join("dest"), None, false);
        for name in ["..", "a/../..", "a\\b"] {
            assert!(FolderPlace::under(&r, name).is_err(), "{name:?}");
        }
        assert!(FolderPlace::new(&Remote::Rclone { fs: "nas:".into() }).is_err());
    }

    #[test]
    fn a_file_and_a_longer_name_sharing_its_start_are_two() {
        let base = TempDir::new("place-folder-prefix");
        let s = bucket(&base);
        s.put_bytes("clip", b"short").unwrap();
        s.put_bytes("clip.opus", b"longer").unwrap();
        s.put_bytes("dir/a", b"a").unwrap();
        s.put_bytes("dir/ab", b"ab").unwrap();
        assert_eq!(s.get("clip").unwrap().unwrap(), b"short");
        assert_eq!(s.get("dir/a").unwrap().unwrap(), b"a");
        s.remove("dir/a").unwrap();
        assert_eq!(s.get("dir/ab").unwrap().unwrap(), b"ab");
        assert_eq!(s.size("clip").unwrap(), Some(5));
    }

    #[test]
    fn a_folder_whose_share_isnt_mounted_or_isnt_there_is_not_used() {
        let base = TempDir::new("place-folder-mount");
        // (A plain folder is named as the mount: it isn't one.)
        let dest = base.join("dest");
        fs::create_dir_all(&dest).unwrap();
        let s = FolderPlace::new(&remote(&dest, Some(base.path()), false)).unwrap();
        for e in [
            s.put_bytes("a/b", b"x").unwrap_err(),
            s.size("a/b").unwrap_err(),
            s.reach("").unwrap_err(),
            files(&s, "").unwrap_err(),
        ] {
            assert_eq!(trouble(&e), Trouble::NotMounted, "{e}");
            assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
        }
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0, "nothing written");
        // A folder that isn't there: not read as empty, nothing made.
        let gone = FolderPlace::new(&remote(&base.join("gone"), None, false)).unwrap();
        for e in [
            gone.get("a/b").unwrap_err(),
            gone.put_bytes("a/b", b"x").unwrap_err(),
            gone.reach("").unwrap_err(),
            files(&gone, "").unwrap_err(),
        ] {
            assert_eq!(trouble(&e), Trouble::NotThere, "{e}");
        }
        assert!(!base.join("gone").exists());
        // A file at its place.
        fs::write(base.join("file"), b"x").unwrap();
        let file = FolderPlace::new(&remote(&base.join("file"), None, false)).unwrap();
        assert_eq!(trouble(&file.ready().unwrap_err()), Trouble::BadPath);
    }

    /// A link below the destination's own folder is an error for whatever reads through it, not
    /// a way to files elsewhere; the destination's own folder may be one.
    #[cfg(unix)]
    #[test]
    fn a_link_in_a_destination_is_not_read_through() {
        use std::os::unix::fs::symlink;
        let base = TempDir::new("place-folder-links");
        let secret = base.join("secret");
        fs::create_dir_all(secret.join("current")).unwrap();
        fs::write(secret.join("current/key"), b"key").unwrap();
        fs::create_dir_all(base.join("dest/job/box")).unwrap();
        symlink(secret.join("current"), base.join("dest/job/box/current")).unwrap();
        symlink(&secret, base.join("dest/job/other")).unwrap();
        symlink(base.join("dest"), base.join("named")).unwrap();
        let p = FolderPlace::new(&remote(&base.join("named"), None, false)).unwrap();
        let back = base.join("back");
        for dir in ["job/box/current", "job/other/current"] {
            assert!(files(&p, dir).is_err(), "{dir}");
            assert!(p.folders(dir).is_err());
            let key = format!("{dir}/key");
            assert!(p.get(&key).is_err() && p.size(&key).is_err());
            assert!(p.fetch(&key, &back, &mut |_, _| true).is_err());
            assert!(p.read(&key, &mut |_| Ok(())).is_err());
        }
        assert!(!back.exists() && !base.join("back.part").exists());
        // The named one being a link is no matter.
        p.put_bytes("job/box/plain", b"x").unwrap();
        assert_eq!(p.get("job/box/plain").unwrap().unwrap(), b"x");
        assert_eq!(files(&p, "job/box").unwrap(), ["plain"]);
    }

    /// Nor written, moved or removed through: nothing behind it is made, changed or gone.
    #[cfg(unix)]
    #[test]
    fn a_link_in_a_destination_is_not_written_through() {
        use std::os::unix::fs::symlink;
        let base = TempDir::new("place-folder-links-write");
        let outside = base.join("outside");
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::write(outside.join("sub/key"), b"key").unwrap();
        fs::create_dir_all(base.join("dest/job")).unwrap();
        symlink(&outside, base.join("dest/job/linked")).unwrap();
        symlink(base.join("dest"), base.join("named")).unwrap();
        let p = FolderPlace::new(&remote(&base.join("named"), None, false)).unwrap();
        let new = base.join("new.bin");
        fs::write(&new, b"new").unwrap();
        let mut go = |_: u64, _: u64| true;
        let mut on = || false;
        let as_is = PutAs::default();
        p.put_bytes("job/own/a", b"a").unwrap();
        for r in [
            p.put("job/linked/sub/key", &new, as_is, &mut go),
            p.put("job/linked/made/x", &new, as_is, &mut go),
            p.replace("job/linked/sub/key", "job/kept/key", &new, as_is, &mut go),
            p.replace("job/own/a", "job/linked/kept/a", &new, as_is, &mut go),
            p.rename("job/linked/sub/key", "job/own/key"),
            p.rename("job/own/a", "job/linked/made/a"),
            p.rename_folder("job/linked/sub", "job/own/sub", &mut on),
            p.rename_folder("job/own", "job/linked/own", &mut on),
            p.remove("job/linked/sub/key"),
            p.remove_all("job/linked/sub"),
            p.remove_all_unless("job/linked/sub", &|| false),
        ] {
            assert_eq!(trouble(&r.unwrap_err()), Trouble::BadPath);
        }
        let there: Vec<_> = fs::read_dir(&outside).unwrap().flatten().collect();
        assert_eq!(there.len(), 1);
        assert_eq!(fs::read(outside.join("sub/key")).unwrap(), b"key");
        assert_eq!(files(&p, "job/own").unwrap(), ["a"]);
        assert_eq!(p.get("job/own/a").unwrap().unwrap(), b"a");
        assert!(!base.join("dest/job/kept").exists());
        // A link in the place of a folder to remove goes itself, not what it leads to.
        p.remove_all_unless("job/linked", &|| false).unwrap();
        assert!(!base.join("dest/job/linked").exists() && outside.join("sub/key").exists());
        // The named one being a link is no matter.
        p.rename("job/own/a", "job/b").unwrap();
        assert_eq!(files(&p, "job").unwrap(), ["b"]);
    }

    #[test]
    fn a_folder_in_a_destination_is_made_by_a_write_and_tells_its_disks_room() {
        let d = TempDir::new("place-folder-under");
        let from = d.join("a");
        fs::write(&from, b"one").unwrap();
        let base = d.join("nas");
        let r = remote(&base, None, false);
        let p = FolderPlace::under(&r, "IDN/site").unwrap();
        // (The destination itself isn't there: nothing is made, no room told.)
        assert!(put(&p, "x/a", &from).is_err());
        assert!(p.space().is_err());
        fs::create_dir(&base).unwrap();
        let s = p.space().unwrap().unwrap();
        assert!(s.total.unwrap() >= s.free.unwrap() && s.total.unwrap() > 0);
        assert!(!base.join("IDN").exists());
        put(&p, "x/a", &from).unwrap();
        assert_eq!(fs::read(base.join("IDN/site/x/a")).unwrap(), b"one");
        assert!(FolderPlace::under(&r, "../x").is_err());
    }

    #[test]
    fn a_folder_set_to_be_made_is_made_by_a_write_only() {
        let base = TempDir::new("place-folder-create");
        let dest = base.join("new/dest");
        let s = FolderPlace::under(&remote(&dest, None, true), "voice").unwrap();
        // Read before anything was written: nothing there, and nothing made.
        s.ready().unwrap();
        assert_eq!(s.get("a/b").unwrap(), None);
        assert!(files(&s, "").unwrap().is_empty() && s.folders("").unwrap().is_empty());
        let to = base.join("got.bin");
        assert!(!s.fetch("a/b", &to, &mut |_, _| true).unwrap());
        s.remove("a/b").unwrap();
        s.remove_all("a").unwrap();
        assert!(s.rename("a/b", "a/c").is_err());
        assert!(!base.join("new").exists(), "nothing made by a read");
        // The first write makes it; so does looking whether it can be written to.
        s.put_bytes("a/b", b"x").unwrap();
        assert_eq!(fs::read(dest.join("voice/a/b")).unwrap(), b"x");
        fs::remove_dir_all(base.join("new")).unwrap();
        s.reach("").unwrap();
        assert!(dest.is_dir());
        // Its share not mounted: never made under the mount point.
        let share = base.join("share");
        fs::create_dir_all(&share).unwrap();
        let unmounted = FolderPlace::new(&remote(&share.join("idn"), Some(&share), true)).unwrap();
        assert!(unmounted.reach("").is_err());
        assert!(put(&unmounted, "a", &dest).is_err());
        assert!(unmounted.put_bytes("a", b"x").is_err() && unmounted.get("a").is_err());
        assert!(!share.join("idn").exists(), "nothing made under the mount");
    }

    /// A disk or share that is gone leaves its empty mount point: refused once the folder
    /// was used, in a program started again too.
    #[test]
    fn a_folder_used_before_and_empty_now_is_not_mounted() {
        let base = TempDir::new("place-folder-marker");
        let (dest, notes, away) = (base.join("dest"), base.join("notes"), base.join("away"));
        fs::create_dir(&dest).unwrap();
        let open = || {
            FolderPlace::under(&remote(&dest, None, false), "IDN")
                .unwrap()
                .noted_in(&notes)
        };
        let top = || {
            FolderPlace::new(&remote(&dest, None, false))
                .unwrap()
                .noted_in(&notes)
        };
        // Brand-new and empty: used; neither a look nor a trial marks it.
        let s = open();
        s.reach("").unwrap();
        assert!(files(&s, "").unwrap().is_empty());
        top().put_bytes(".idn-test.0123", b"x").unwrap();
        top().remove(".idn-test.0123").unwrap();
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
        s.put_bytes("a", b"a").unwrap();
        assert!(dest.join(MARKER).is_file());
        assert_eq!(files(&top(), "").unwrap(), ["IDN/a"], "not listed");
        // Gone: what it leaves is empty.
        fs::rename(&dest, &away).unwrap();
        fs::create_dir(&dest).unwrap();
        for p in [s.clone(), open()] {
            for e in [
                p.reach("").unwrap_err(),
                p.put_bytes("b", b"b").unwrap_err(),
                files(&p, "").unwrap_err(),
            ] {
                assert_eq!(trouble(&e), Trouble::NotMounted, "{e}");
            }
        }
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0, "nothing written");
        // A new disk in its place, said so by hand; then the old one back.
        fs::write(dest.join(MARKER), b"").unwrap();
        open().put_bytes("c", b"c").unwrap();
        fs::remove_dir_all(&dest).unwrap();
        fs::rename(&away, &dest).unwrap();
        assert_eq!(open().get("a").unwrap().unwrap(), b"a");
        // Only the file removed, on the same device: made again by the next write.
        fs::remove_file(dest.join(MARKER)).unwrap();
        open().put_bytes("d", b"d").unwrap();
        assert!(dest.join(MARKER).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_marked_folder_on_another_device_is_not_mounted() {
        let base = TempDir::new("place-folder-device");
        let (dest, notes) = (base.join("share/dest"), base.join("notes"));
        fs::create_dir(base.join("share")).unwrap();
        let open = || {
            FolderPlace::new(&remote(&dest, None, true))
                .unwrap()
                .noted_in(&notes)
        };
        let s = open();
        s.put_bytes("a", b"a").unwrap();
        // Removed on the same device: made again.
        fs::remove_dir_all(&dest).unwrap();
        s.reach("").unwrap();
        s.put_bytes("a", b"a").unwrap();
        let note = s.note.clone().unwrap();
        let elsewhere = || {
            let mut v: serde_json::Value =
                serde_json::from_slice(&fs::read(&note).unwrap()).unwrap();
            v["device"] = (v["device"].as_u64().unwrap() + 1).into();
            fs::write(&note, v.to_string()).unwrap();
        };
        // The device's number is another after a restart: with its file it is the one, and
        // the note follows.
        elsewhere();
        assert_eq!(open().get("a").unwrap().unwrap(), b"a");
        assert_eq!(
            open().device_noted(),
            Noted::On(device_of(&fs::metadata(&dest).unwrap()))
        );
        // Without: another's files under the mount point, or none there at all.
        elsewhere();
        fs::remove_file(dest.join(MARKER)).unwrap();
        let e = open().put_bytes("b", b"b").unwrap_err();
        assert_eq!(trouble(&e), Trouble::NotMounted, "{e}");
        fs::remove_dir_all(&dest).unwrap();
        let e = open().reach("").unwrap_err();
        assert_eq!(trouble(&e), Trouble::NotMounted, "{e}");
        assert!(!dest.exists(), "nothing made under the mount");
    }

    /// A damaged note isn't "never used": an unmarked folder isn't written to, a marked one is
    /// the one it was, and noted anew.
    #[test]
    fn a_folder_with_a_damaged_note_is_used_only_when_marked() {
        let base = TempDir::new("place-folder-note-damaged");
        let (dest, notes) = (base.join("dest"), base.join("notes"));
        fs::create_dir(&dest).unwrap();
        let open = || {
            FolderPlace::new(&remote(&dest, None, true))
                .unwrap()
                .noted_in(&notes)
        };
        let s = open();
        s.put_bytes("a", b"a").unwrap();
        let note = s.note.clone().unwrap();
        fs::write(&note, b"").unwrap();
        fs::remove_file(dest.join(MARKER)).unwrap();
        let e = open().put_bytes("b", b"b").unwrap_err();
        assert_eq!(trouble(&e), Trouble::NotMounted, "{e}");
        assert!(!dest.join("b").exists() && !dest.join(MARKER).exists());
        fs::write(dest.join(MARKER), b"").unwrap();
        open().put_bytes("b", b"b").unwrap();
        assert!(matches!(open().device_noted(), Noted::On(_)));
        assert_eq!(idn_common::fsutil::set_aside_copies(&note).len(), 1);
    }

    /// A folder's removal ends between two files when told to, what is left whole; the next
    /// goes on with it, and what a link in it leads to stays.
    #[test]
    fn a_folders_removal_stops_between_files_when_told() {
        let base = TempDir::new("place-folder-remove-stop");
        let s = bucket(&base);
        for p in ["old/a/1", "old/a/2", "old/b/3", "kept/1"] {
            s.put_bytes(p, b"x").unwrap();
        }
        let asked = std::cell::Cell::new(0);
        let left = || files(&s, "").unwrap();
        // (Asked before each entry: a folder, then its first file, then its second.)
        let e = s
            .remove_all_unless("old", &|| asked.replace(asked.get() + 1) >= 2)
            .unwrap_err();
        assert_eq!(trouble(&e), Trouble::Stopped, "{e}");
        assert_eq!(left().len(), 3, "{:?}", left());
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            base.join("dest/voice/kept"),
            base.join("dest/voice/old/link"),
        )
        .unwrap();
        s.remove_all_unless("old", &|| false).unwrap();
        assert_eq!(left(), ["kept/1"]);
        assert!(!base.join("dest/voice/old").exists());
        s.remove_all_unless("old", &|| false).unwrap();
        assert!(s.remove_all_unless("", &|| false).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_listing_passes_over_odd_names() {
        use std::os::unix::ffi::OsStrExt as _;
        let base = TempDir::new("place-folder-odd");
        let s = bucket(&base);
        s.put_bytes("songs/a.wav", b"a").unwrap();
        let songs = base.join("dest/voice/songs");
        fs::write(songs.join(std::ffi::OsStr::from_bytes(b"caf\xe9.wav")), "x").unwrap();
        fs::write(songs.join("a\\b.wav"), "x").unwrap();
        fs::create_dir_all(songs.join("c\\d")).unwrap();
        assert_eq!(files(&s, "").unwrap(), ["songs/a.wav"]);
        assert!(s.folders("songs").unwrap().is_empty());
    }
}
