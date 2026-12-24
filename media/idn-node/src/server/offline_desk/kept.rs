//! The recordings fetched for the offline desk (idn-node.md §N.49), each in a folder of its
//! own named as the recording: which recording of the library a folder is a copy of
//! ([`Item`]), and room made for another ([`make_room`]).
//!
//! One recording is kept at a time. A folder in the way holds more than a copy when its
//! desk's mix versions or edit lists never reached the library (it was away): those are
//! sent first, and where that can't be done they stay on this machine, without the sound,
//! until they are ([`Left`]), or until they are discarded ([`discard`]).

use super::mirror::{self, Puts};
use crate::refused::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_library::recording;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The file in a fetched recording's folder that says which recording it is.
const ITEM: &str = ".library-item.json";

/// Which recording of the site's library a folder here is a copy of. Its id, never its
/// name: another recording may have the name later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Item {
    /// Its library item's id.
    pub id: String,
    pub name: String,
}

impl Item {
    /// The recording the folder `dir` is a copy of; `None`: not said there.
    pub fn of(dir: &Path) -> Option<Item> {
        let b = idn_common::fsutil::read_capped(&dir.join(ITEM), 1 << 16).ok()?;
        let v: Value = serde_json::from_slice(&b).ok()?;
        Some(Item {
            id: v["id"].as_str()?.to_owned(),
            name: v["name"].as_str()?.to_owned(),
        })
    }

    /// Said in the folder `dir` (made when missing).
    pub fn note(&self, dir: &Path) -> Result<(), String> {
        let v = json!({ "id": self.id, "name": self.name });
        std::fs::create_dir_all(dir)
            .and_then(|()| {
                idn_common::fsutil::write_atomic(&dir.join(ITEM), v.to_string().as_bytes())
            })
            .map_err(|e| format!("{}: {e}", dir.display()))
    }
}

/// A fetched recording with mix versions or edit lists the library doesn't have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Left {
    /// The recording's name.
    pub recording: String,
    pub folder: PathBuf,
    /// The files not in the library as they are here.
    pub files: Vec<String>,
}

impl Left {
    /// What the folder `dir` has that the library doesn't; `None`: nothing.
    pub fn of(dir: &Path) -> Option<Left> {
        let files = Puts::unsent(dir);
        (!files.is_empty()).then(|| Left {
            recording: Item::of(dir).map_or_else(|| folder_name(dir), |i| i.name),
            folder: dir.to_owned(),
            files,
        })
    }

    pub fn json(&self) -> Value {
        json!({
            "recording": self.recording,
            "folder": self.folder.to_string_lossy(),
            "files": self.files,
        })
    }
}

fn folder_name(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The fetched recordings' folders in `root`, in order.
fn folders(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    out.sort();
    out
}

/// What of the recordings fetched into `root` the library doesn't have, but for the folder
/// `running` (the running desk's: sent as it goes).
pub(super) fn left_in(root: &Path, running: Option<&Path>) -> Vec<Left> {
    folders(root)
        .iter()
        .filter(|d| Some(d.as_path()) != running)
        .filter_map(|d| Left::of(d))
        .collect()
}

/// The folders a desk, or its mirror, works in now: none of them is discarded.
#[derive(Clone, Default)]
pub(super) struct InUse(Arc<Mutex<Vec<PathBuf>>>);

/// A folder in use until this is dropped.
pub(super) struct Held {
    all: InUse,
    dir: PathBuf,
}

impl InUse {
    pub fn hold(&self, dir: &Path) -> Held {
        let dir = one_way(dir);
        self.0.lock_ok().push(dir.clone());
        Held {
            all: self.clone(),
            dir,
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut all = self.all.0.lock_ok();
        // (Held twice by a desk and its mirror: one of the two.)
        if let Some(i) = all.iter().position(|d| *d == self.dir) {
            all.swap_remove(i);
        }
    }
}

/// A folder's path written one way, however it was given.
fn one_way(dir: &Path) -> PathBuf {
    dir.canonicalize().unwrap_or_else(|_| dir.to_owned())
}

/// What a [`discard`] did.
#[derive(Debug, Default)]
pub(super) struct Discarded {
    pub gone: Vec<Left>,
    /// What couldn't be moved out (it is as it was) or removed after that, with why.
    pub failed: Vec<String>,
}

/// The unsent work of `folder` (as [`Left::json`] names it), or of every folder with some,
/// removed for good with its folder: only one of [`left_in`]'s, found by comparing, never
/// by its path being taken. `None`: one of them is in use, nothing was removed. The caller
/// sees to it that no room is made meanwhile.
pub(super) fn discard(
    root: &Path,
    folder: Option<&str>,
    running: Option<&Path>,
    in_use: &InUse,
) -> Result<Option<Discarded>, Refusal> {
    let mut these = left_in(root, running);
    if let Some(f) = folder {
        if running.is_some_and(|r| r.to_string_lossy() == f) {
            return Err(Code::InUse.why(format!(
                "the offline desk is running on {f}: stop it first (start: false)"
            )));
        }
        these.retain(|l| l.folder.to_string_lossy() == f);
        if these.is_empty() {
            return Err(Code::NotFound.why(format!(
                "{f} is not a folder `unsent` lists now (sent or discarded already?)"
            )));
        }
    }
    let mut done = Discarded::default();
    if these.is_empty() {
        return Ok(Some(done));
    }
    // Each folder is moved out in one step, then removed: never one half there.
    let out = root.with_file_name("discarded");
    let clear_out = || match std::fs::remove_dir_all(&out) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    };
    // (Left by a Node that ended in the middle of it.)
    clear_out()
        .and_then(|()| std::fs::create_dir_all(&out))
        .map_err(|e| Code::Internal.why(format!("{}: {e}", out.display())))?;
    {
        // (Held over the moves: a desk started now finds its folder in use or gone.)
        let used = in_use.0.lock_ok();
        if these.iter().any(|l| used.contains(&one_way(&l.folder))) {
            let _ = clear_out();
            return Ok(None);
        }
        for (n, l) in these.into_iter().enumerate() {
            match rename(&l.folder, &out.join(n.to_string())) {
                Ok(()) => done.gone.push(l),
                Err(e) => done.failed.push(e),
            }
        }
    }
    if let Err(e) = clear_out() {
        done.failed.push(format!("{}: {e}", out.display()));
    }
    Ok(Some(done))
}

/// Sends the desk's files of the folder given that the library doesn't have to the library
/// item with the id given.
pub(super) type SendRest<'a> = dyn FnMut(&Path, &str) -> Result<(), String> + 'a;

/// Room made in `root` for recording `item`: every other fetched recording removed, its
/// desk's files the library doesn't have sent by `send` first. Where any of them is still
/// not there after that, they stay, without the sound. The folder `item` goes in (the one
/// it was fetched into before, whatever its name was then, else a new one, never one that
/// holds another recording), and what stayed.
pub(super) fn make_room(
    root: &Path,
    item: &Item,
    send: &mut SendRest<'_>,
    log: &dyn Fn(&str),
) -> Result<(PathBuf, Vec<Left>), String> {
    let is_it = |d: &Path| Item::of(d).is_some_and(|i| i.id == item.id);
    for old in folders(root) {
        if !is_it(&old) {
            clear(&old, send, log);
        }
    }
    let dir = root.join(&item.name);
    if !is_it(&dir) {
        // (Another recording's by this name, its files kept: they go on under another.)
        if dir.exists() {
            let free = (2..10_000)
                .map(|n| root.join(format!("{} ({n})", item.name)))
                .find(|p| !p.exists())
                .ok_or_else(|| format!("{}: no free name beside it", dir.display()))?;
            rename(&dir, &free)?;
        }
        if let Some(before) = folders(root).into_iter().find(|d| is_it(d)) {
            rename(&before, &dir)?;
        }
    }
    item.note(&dir)?;
    let left = left_in(root, Some(&dir));
    Ok((dir, left))
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::rename(from, to).map_err(|e| format!("{} to {}: {e}", from.display(), to.display()))
}

/// The fetched recording in `dir` removed once the library has all its desk made; else
/// only its sound is.
fn clear(dir: &Path, send: &mut SendRest<'_>, log: &dyn Fn(&str)) {
    if !Puts::unsent(dir).is_empty() || !Puts::taken_away(dir).is_empty() {
        let sent = match Item::of(dir) {
            Some(i) => send(dir, &i.id),
            None => Err("which recording of the library it is isn't known".into()),
        };
        if let Err(e) = sent {
            log(&format!(
                "offline desk: {}: a mix version or edit list not sent back: {e}",
                folder_name(dir)
            ));
        }
    }
    // (Looked at again: one open on another machine is not sent, and that is no error.)
    let gone = if Puts::unsent(dir).is_empty() {
        std::fs::remove_dir_all(dir)
    } else {
        drop_sound(dir)
    };
    if let Err(e) = gone {
        log(&format!("offline desk: {}: {e}", dir.display()));
    }
}

/// Everything in the fetched recording's folder `dir` removed but the desk's files and what
/// a mirror begun there again needs to send them. It carries the growing mark from then: a
/// copy cut short, never played as it is.
fn drop_sound(dir: &Path) -> std::io::Result<()> {
    recording::mark_growing(dir)?;
    for e in std::fs::read_dir(dir)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let stays = recording::desk_file(&name)
            || [
                recording::SESSION,
                recording::LOCK,
                mirror::SENT,
                mirror::OURS,
                ITEM,
            ]
            .contains(&name.as_str());
        if stays {
            continue;
        }
        if e.file_type()?.is_dir() {
            std::fs::remove_dir_all(e.path())?;
        } else {
            std::fs::remove_file(e.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
