//! What a restore still owes: the files of the copy it meant to fetch and hasn't, kept on
//! the disk until it has, so a copy to the cloud meanwhile leaves them as they are there.

use super::plan::LIBRARY_DIR;
use idn_common::fsutil::{Saved, copy_aside, read_saved};
use serde_json::json;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

/// Above this many files owed, [`owed_rules`] leaves out their top folders instead of
/// each file: a rule a file would make each look at the folder slow.
pub(super) const OWED_EACH: usize = 2000;

/// The file in `dir` (a program's own folder) that keeps what a restore of `job` still
/// owes ([`Ask::owed`](super::Ask::owed)).
pub fn owed_file(dir: &Path, job: &str) -> PathBuf {
    let name: String = job
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join(format!("{OWED_PREFIX}{name}.json"))
}

const OWED_PREFIX: &str = "cloud-restore-owed.";

/// Every [`owed_file`] of `dir` deleted: its copies are no longer this program's.
pub fn forget_owed(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(OWED_PREFIX) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// `owed` kept in `file`; none: the file deleted. A damaged list there is set aside first.
/// A failure is logged, and leaves what was there.
pub(super) fn keep_owed(file: &Path, owed: &BTreeSet<String>) {
    let kept = keep_damaged(file).and_then(|()| {
        if !owed.is_empty() {
            return idn_common::fsutil::write_private(file, json!(owed).to_string().as_bytes());
        }
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    });
    if let Err(e) = kept {
        idn_open_protocol::log::log(&format!("cloud restore: {}: {e}", file.display()));
    }
}

/// A copy of `file` set aside when it is a damaged list. (The list itself stays until the new
/// one is in its place: with none there, a copy to the cloud would take it for nothing owed.)
fn keep_damaged(file: &Path) -> io::Result<()> {
    if let Ok(Owed::Damaged(why)) = read_owed(file) {
        let aside = copy_aside(file)?;
        idn_open_protocol::log::log(&format!(
            "cloud restore: the list of what a restore still owes was damaged ({why}): made \
             anew, the old one set aside as {}",
            aside.display()
        ));
    }
    Ok(())
}

/// What `file` ([`owed_file`]) says.
enum Owed {
    /// The files a restore still owes; none without a file.
    Files(Vec<String>),
    /// It reads, but not as such a list: what it held is lost. Why.
    Damaged(String),
}

/// `file` read, and left where it is whatever is in it: the next to ask must not find it
/// gone. The error: it can't be read now. (Of no kind of its own: a file here refused is not
/// the location refusing.)
fn read_owed(file: &Path) -> io::Result<Owed> {
    // (What doesn't parse is handed on as read: a file refused here is moved aside.)
    let read = read_saved(file, |b| {
        Some(serde_json::from_slice::<Vec<String>>(b).map_err(|e| e.to_string()))
    });
    match read {
        Saved::Read(None) => Ok(Owed::Files(Vec::new())),
        Saved::Read(Some(Ok(owed))) => Ok(Owed::Files(owed)),
        Saved::Read(Some(Err(e))) => Ok(Owed::Damaged(format!("{}: {e}", file.display()))),
        Saved::Unread(why) | Saved::Damaged(why) => Err(io::Error::other(format!(
            "the list of the files a restore still owes can't be read, and nothing is copied or \
             restored without it: {why}"
        ))),
    }
}

/// The files an earlier restore still owes, for one that begins now: none known where the
/// list is damaged, as this one looks at the whole copy and makes the list anew. An error
/// when `file` can't be read now.
pub(crate) fn owed_before(file: &Path) -> io::Result<Vec<String>> {
    Ok(match read_owed(file)? {
        Owed::Files(owed) => owed,
        Owed::Damaged(_) => Vec::new(),
    })
}

/// What a copy to the cloud leaves as it is in the copy (the job's rules to add,
/// [`crate::Job::exclude`]) while a restore owes files (`file`: [`owed_file`]): each
/// file it meant to fetch and didn't. Without them, the copy would take a file not yet
/// back for one deleted here, or put the one here in the place of the copy's. They end
/// when a restore of the job ends with nothing owed. An error when `file` can't be read,
/// or is damaged (until a restore has made it anew): the job isn't copied then.
pub fn owed_rules(file: &Path) -> io::Result<Vec<String>> {
    let owed = match read_owed(file)? {
        Owed::Files(owed) => owed,
        Owed::Damaged(why) => {
            return Err(io::Error::other(format!(
                "the list of the files a restore still owes is damaged, and nothing is copied \
                 until this job is restored again: {why}"
            )));
        }
    };
    let escaped = idn_library::recording::glob_escaped;
    if owed.len() <= OWED_EACH {
        return Ok(owed.iter().map(|p| format!("/{}", escaped(p))).collect());
    }
    let tops: BTreeSet<String> = owed
        .iter()
        .map(|p| {
            // (Of a library's own folder, the folder in it: its index is still copied.)
            let from = if p.starts_with(LIBRARY_DIR) {
                LIBRARY_DIR.len()
            } else {
                0
            };
            match p[from..].find('/') {
                Some(end) => format!("/{}/**", escaped(&p[..from + end])),
                None => format!("/{}", escaped(p)),
            }
        })
        .collect();
    Ok(tops.into_iter().collect())
}
