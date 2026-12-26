//! The **named files** a desk keeps of a recording ([`NamedFiles`]): its mix versions
//! (idn-mixer.md §M.36) and its clip edit lists (§M.37), each of a name the operator
//! gives, in one of two places ([`Store`]): with the recording, in its folder, or on one
//! machine only, in a folder of that machine's own ([`Places`]). The one place that knows
//! their files' names, how one is written, moved and removed, and which of them changed
//! since they were last sent to the library ([`desk_files_unsent`]); what is in them is
//! the desk's.

use super::{EDIT_PREFIX, EDIT_SUFFIX, EDIT_UNDO_SUFFIX, MIX_NAME_MAX, desk_file};
use idn_common::fsutil::{keep_as, read_capped, write_atomic};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[cfg(test)]
mod tests;

/// A mix version's file: `mix.NAME.jsonl`.
pub(super) const MIX_PREFIX: &str = "mix.";
pub(super) const MIX_SUFFIX: &str = ".jsonl";
/// A mix version's file read, at most (bytes), and an edit list's.
const MIX_MAX: u64 = 512 << 20;
const EDIT_MAX: u64 = 64 << 20;

/// Where a named file is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Store {
    /// On this machine only, in the desk's state folder: never with the recording, so
    /// never sent to the library's copy nor seen by another machine.
    Local,
    /// With the recording, in its folder (for a recording of the media library, or its
    /// mirror on another machine, that is the library's copy).
    Library,
}

impl Store {
    /// As the API names it: `"local"` or `"library"`.
    pub fn name(self) -> &'static str {
        match self {
            Store::Local => "local",
            Store::Library => "library",
        }
    }

    /// From the API's name.
    pub fn parse(s: &str) -> Option<Store> {
        match s {
            "local" => Some(Store::Local),
            "library" => Some(Store::Library),
            _ => None,
        }
    }

    /// The other place.
    pub fn other(self) -> Store {
        match self {
            Store::Local => Store::Library,
            Store::Library => Store::Local,
        }
    }
}

/// Whether `name` names a mix version or an edit list: 1–40 of `A–Z a–z 0–9 - _`.
pub fn file_name_ok(name: &str) -> bool {
    (1..=MIX_NAME_MAX).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// One kind of named files. Each is a file of its own, the one before it kept beside it
/// as `.bak`; an edit list has its history in a file beside it too, which goes where the
/// list goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedFiles {
    /// Mix versions: `mix.NAME.jsonl`.
    Mix,
    /// Clip edit lists: `edit.NAME.json`, the history `edit.NAME.undo.jsonl`.
    Edit,
}

impl NamedFiles {
    /// What a file of the kind starts and ends with.
    fn ends(self) -> (&'static str, &'static str) {
        match self {
            NamedFiles::Mix => (MIX_PREFIX, MIX_SUFFIX),
            NamedFiles::Edit => (EDIT_PREFIX, EDIT_SUFFIX),
        }
    }

    /// One of the kind, in words.
    fn word(self) -> &'static str {
        match self {
            NamedFiles::Mix => "version",
            NamedFiles::Edit => "list",
        }
    }

    /// The file of `name` in the folder that keeps it (`None`: not a name).
    pub fn file(self, name: &str) -> Option<String> {
        let (prefix, suffix) = self.ends();
        file_name_ok(name).then(|| format!("{prefix}{name}{suffix}"))
    }

    /// The file of `name`'s history (`None`: not a name, or a kind without one).
    pub fn history(self, name: &str) -> Option<String> {
        match self {
            NamedFiles::Mix => None,
            NamedFiles::Edit => {
                file_name_ok(name).then(|| format!("{EDIT_PREFIX}{name}{EDIT_UNDO_SUFFIX}"))
            }
        }
    }

    /// `name`'s file, refused when it is not a name.
    fn needed(self, name: &str) -> io::Result<String> {
        self.file(name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                match self {
                    NamedFiles::Mix => "not a version's name",
                    NamedFiles::Edit => "not an edit list's name",
                },
            )
        })
    }

    fn taken(self) -> io::Error {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("a {} of that name is there", self.word()),
        )
    }

    /// The names kept in folder `dir` (a recording's, or a machine's own for one), in
    /// order.
    pub fn names(self, dir: &Path) -> Vec<String> {
        let (prefix, suffix) = self.ends();
        let mut out: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                let name = n.strip_prefix(prefix)?.strip_suffix(suffix)?;
                file_name_ok(name).then(|| name.to_owned())
            })
            .collect();
        out.sort();
        out
    }

    /// A recording's as they are listed: `{"name", "store"}` each, those with the
    /// recording (in `dir`, its folder) and those in `local` (this machine's folder for
    /// it), by name.
    pub fn listing(self, dir: &Path, local: Option<&Path>) -> Vec<Value> {
        let mut all: Vec<(String, Store)> = self
            .names(dir)
            .into_iter()
            .map(|n| (n, Store::Library))
            .collect();
        if let Some(l) = local {
            all.extend(self.names(l).into_iter().map(|n| (n, Store::Local)));
        }
        all.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.name().cmp(b.1.name())));
        all.into_iter()
            .map(|(n, s)| json!({"name": n, "store": s.name()}))
            .collect()
    }

    /// Whether folder `dir` keeps `name`.
    pub fn there(self, dir: &Path, name: &str) -> bool {
        self.file(name).is_some_and(|f| dir.join(f).is_file())
    }

    /// What `name`'s file in folder `dir` holds: `None` when it has none of that name.
    pub fn read(self, dir: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
        let most = match self {
            NamedFiles::Mix => MIX_MAX,
            NamedFiles::Edit => EDIT_MAX,
        };
        match read_capped(&dir.join(self.needed(name)?), most) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `name` written whole into folder `dir` (made when it isn't there; through a
    /// temporary file), the file it replaces kept beside it as `.bak`.
    pub fn save(self, dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
        let file = self.needed(name)?;
        let path = dir.join(&file);
        keep_as(&path, &dir.join(bak(&file)))?;
        write_atomic(&path, bytes)
    }

    /// The last [`save`](Self::save) of `name` in folder `dir` taken back: the file it
    /// kept beside it given its name again, which takes no room on the disk.
    pub fn unsave(self, dir: &Path, name: &str) -> io::Result<()> {
        let file = self.needed(name)?;
        let kept = dir.join(bak(&file));
        std::fs::rename(&kept, dir.join(&file))?;
        // (Two names of one file, when the save changed nothing: the rename leaves both.)
        let _ = std::fs::remove_file(&kept);
        Ok(())
    }

    /// `from` in folder `dir` named `to`, its history with it, its file holding `bytes`
    /// from then (what is in it may say its name). Refused (`AlreadyExists`) over one of
    /// that name. An error leaves it under its old name.
    pub fn rename(self, dir: &Path, from: &str, to: &str, bytes: &[u8]) -> io::Result<()> {
        let (old, new) = (self.needed(from)?, self.needed(to)?);
        if self.there(dir, to) {
            return Err(self.taken());
        }
        write_atomic(&dir.join(&new), bytes)?;
        let _ = std::fs::remove_file(dir.join(bak(&new)));
        if let (Some(a), Some(b)) = (self.history(from), self.history(to)) {
            match std::fs::rename(dir.join(a), dir.join(b)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    let _ = std::fs::remove_file(dir.join(&new));
                    return Err(e);
                }
                _ => {}
            }
        }
        std::fs::remove_file(dir.join(&old))?;
        let _ = std::fs::remove_file(dir.join(bak(&old)));
        Ok(())
    }

    /// `name` removed from folder `dir`, the one before it and its history too.
    pub fn remove(self, dir: &Path, name: &str) -> io::Result<()> {
        let file = self.needed(name)?;
        std::fs::remove_file(dir.join(&file))?;
        self.clear_beside(dir, name, &file);
        Ok(())
    }

    /// What is kept beside `name`'s `file` in folder `dir` removed.
    fn clear_beside(self, dir: &Path, name: &str, file: &str) {
        let _ = std::fs::remove_file(dir.join(bak(file)));
        if let Some(h) = self.history(name) {
            let _ = std::fs::remove_file(dir.join(h));
        }
    }

    /// `name` moved with its history from folder `from` to folder `to`: written whole
    /// there (through temporary files), then removed in `from`. Refused (`AlreadyExists`)
    /// when `to` has one of that name, unless `replace`: then the one replaced is kept
    /// there as `.bak`. (With none replaced, a mix version's own one before goes with it;
    /// an edit list has its history for that.) An error leaves it where it was.
    pub fn move_to(self, name: &str, from: &Path, to: &Path, replace: bool) -> io::Result<()> {
        let file = self.needed(name)?;
        let (src, dst) = (from.join(&file), to.join(&file));
        let bytes = std::fs::read(&src)?;
        let replaced = match std::fs::read(&dst) {
            Ok(_) if !replace => return Err(self.taken()),
            Ok(old) => Some(old),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        // (All read before anything is written: what can't be read now is not taken for
        // not there, and lost with the move.)
        let kept = |file: &str| match std::fs::read(from.join(file)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
        let before = match (&replaced, self) {
            (Some(old), _) => Some(old.clone()),
            (None, NamedFiles::Mix) => kept(&bak(&file))?,
            (None, NamedFiles::Edit) => None,
        };
        let history = match self.history(name) {
            Some(h) => {
                let b = kept(&h)?;
                Some((h, b))
            }
            None => None,
        };
        std::fs::create_dir_all(to)?;
        if let Some(b) = &before {
            write_atomic(&to.join(bak(&file)), b)?;
        }
        if let Some((h, b)) = history {
            match b {
                Some(b) => write_atomic(&to.join(&h), &b)?,
                None => {
                    let _ = std::fs::remove_file(to.join(&h));
                }
            }
        }
        write_atomic(&dst, &bytes)?;
        if let Err(e) = std::fs::remove_file(&src) {
            // (Not in two places: the new copy taken back, the one replaced put back.)
            let _ = match &replaced {
                Some(old) => write_atomic(&dst, old),
                None => std::fs::remove_file(&dst),
            };
            return Err(e);
        }
        self.clear_beside(from, name, &file);
        Ok(())
    }
}

/// The name the one before `file` is kept under.
fn bak(file: &str) -> String {
    format!("{file}.bak")
}

/// The two folders a recording's named files are kept in on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Places {
    library: PathBuf,
    local: PathBuf,
}

impl Places {
    /// Those of the recording in the folder `recording`, `local` this machine's own for it.
    pub fn new(recording: &Path, local: PathBuf) -> Places {
        Places {
            library: recording.to_owned(),
            local,
        }
    }

    /// The folder that keeps `store`'s.
    pub fn dir(&self, store: Store) -> &Path {
        match store {
            Store::Library => &self.library,
            Store::Local => &self.local,
        }
    }

    /// Where `name` is kept: this machine's own folder first, then the recording's;
    /// `None`: in neither.
    pub fn find(&self, kind: NamedFiles, name: &str) -> Option<Store> {
        [Store::Local, Store::Library]
            .into_iter()
            .find(|s| kind.there(self.dir(*s), name))
    }

    /// `name` moved to `to` from the other place ([`NamedFiles::move_to`]).
    pub fn move_to(
        &self,
        kind: NamedFiles,
        name: &str,
        to: Store,
        replace: bool,
    ) -> io::Result<()> {
        kind.move_to(name, self.dir(to.other()), self.dir(to), replace)
    }

    /// After one was taken out of `from`: this machine's folder for the recording removed
    /// too, when that was its last file.
    pub fn tidy(&self, from: Store) {
        if from == Store::Local {
            let _ = std::fs::remove_dir(&self.local);
        }
    }
}

/// The desk's files of a folder, each with its bytes and modification time (nanoseconds).
pub type DeskFiles = BTreeMap<String, (u64, u128)>;

/// The desk's files in `dir` now ([`desk_file`]: mix versions, edit lists and their
/// histories; never an edit list's lock).
pub fn desk_files(dir: &Path) -> DeskFiles {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let m = e.metadata().ok().filter(|m| m.is_file())?;
            let t = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            desk_file(&name).then_some((name, (m.len(), t)))
        })
        .collect()
}

/// Those of `now` that are not as they were `sent`: made or changed since.
pub fn desk_files_unsent(now: &DeskFiles, sent: &DeskFiles) -> Vec<String> {
    now.iter()
        .filter(|(f, st)| sent.get(*f) != Some(*st))
        .map(|(f, _)| f.clone())
        .collect()
}

/// Those of `known` that are not among `now`: taken away since.
pub fn desk_files_gone<'a>(
    now: &DeskFiles,
    known: impl IntoIterator<Item = &'a String>,
) -> Vec<String> {
    known
        .into_iter()
        .filter(|f| !now.contains_key(*f))
        .cloned()
        .collect()
}
