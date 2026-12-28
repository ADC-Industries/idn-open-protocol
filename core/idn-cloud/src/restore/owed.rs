//! What a restore still owes: the files of the copy it meant to fetch and hasn't, kept on
//! the disk until it has, so a copy to the cloud meanwhile leaves them as they are there.
//!
//! The list is each site's own ([`crate::Plan::site`]), and outlives the plan: a machine that
//! leaves its site, or whose copies are turned off, and that comes back to the same copy, still
//! has it. (Deleted with the plan, the next copy took the files not yet fetched for deleted here,
//! and they went for good with the copy's `removed`.) Another site's copy knows nothing of it.

use super::plan::LIBRARY_DIR;
use idn_common::code::Code;
use idn_common::fsutil::{Saved, copy_aside, read_saved};
use serde_json::json;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

/// Above this many files owed, [`owed_rules`] leaves out their top folders instead of
/// each file: a rule a file would make each look at the folder slow.
pub(super) const OWED_EACH: usize = 2000;

/// The file in `dir` (a program's own folder) that keeps what a restore of `job` still
/// owes ([`Ask::owed`](super::Ask::owed)) in the site `site` ("" none).
pub fn owed_file(dir: &Path, site: &str, job: &str) -> PathBuf {
    let name = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let of = match site {
        "" => String::new(),
        site => format!(".{}", name(site)),
    };
    dir.join(format!("cloud-restore-owed.{}{of}.json", name(job)))
}

/// [`owed_file`], for a copy or a restore that begins now: what a restore made in no site
/// still owes (one a new machine began before it was in one) is the site's from then on. An
/// error when either list can't be read now. Not while a restore runs, which writes its own.
pub(crate) fn owed_file_now(dir: &Path, site: &str, job: &str) -> io::Result<PathBuf> {
    let (file, before) = (owed_file(dir, site, job), owed_file(dir, "", job));
    if site.is_empty() {
        return Ok(file);
    }
    match read_owed(&before)? {
        Owed::Files(owed) if owed.is_empty() => {}
        Owed::Files(owed) => {
            // (Where the site's is damaged, both stay until a restore has made that anew.)
            if let Owed::Files(more) = read_owed(&file)? {
                keep_owed(&file, &owed.into_iter().chain(more).collect())?;
                keep_owed(&before, &BTreeSet::new())?;
            }
        }
        // (Not known what it held: nor then what the site's copy is to leave alone.)
        // The site's own list, where it has one, is set aside first: a person can still read it,
        // and the restore that makes the list anew looks at the whole copy.
        Owed::Damaged(_) => {
            if file.exists() {
                let aside = copy_aside(&file)?;
                idn_open_protocol::log::log(&format!(
                    "cloud restore: a damaged list of what a restore still owes takes the place \
                     of this site's, set aside as {}",
                    aside.display()
                ));
            }
            match std::fs::rename(&before, &file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(io::Error::other(format!("{}: {e}", before.display())));
                }
                _ => {}
            }
        }
    }
    Ok(file)
}

/// `owed` kept in `file`; none: the file deleted. A damaged list there is set aside first.
/// A failure leaves what was there. (Of no kind of its own, as [`read_owed`]'s.)
pub(super) fn keep_owed(file: &Path, owed: &BTreeSet<String>) -> io::Result<()> {
    let kept = keep_damaged(file).and_then(|()| {
        if !owed.is_empty() {
            return idn_common::fsutil::write_private(file, json!(owed).to_string().as_bytes());
        }
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    });
    kept.map_err(|e| {
        io::Error::other(format!(
            "the list of the files a restore still owes: {}: {e}",
            file.display()
        ))
    })
}

/// [`keep_owed`] once the restore is under way: a failure is logged, and the list as it was
/// stays, which holds more than is owed now, never less than was owed before.
pub(super) fn keep_owed_now(file: &Path, owed: &BTreeSet<String>) {
    if let Err(e) = keep_owed(file, owed) {
        idn_open_protocol::log::log(&format!("cloud restore: {e}"));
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
        Saved::Unread(why) | Saved::Damaged(why) => Err(Code::Busy.io(format_args!(
            "the list of the files a restore still owes can't be read, and nothing is copied or \
             restored without it: {why}"
        ))),
    }
}

/// The files an earlier restore still owes, for one that begins now; `None` where the list is
/// damaged: not known, and this one, which looks at the whole copy, makes the list anew. An
/// error when `file` can't be read now.
pub(crate) fn owed_before(file: &Path) -> io::Result<Option<Vec<String>>> {
    Ok(match read_owed(file)? {
        Owed::Files(owed) => Some(owed),
        Owed::Damaged(_) => None,
    })
}

/// What a copy to the cloud says of the files it leaves out because a restore still owes them
/// (`file`: [`owed_file`]); "" none, or not known ([`owed_rules`] is then an error). (Not said,
/// a restore that was cut short kept files out of every later copy, each told as whole.)
pub(crate) fn owed_warning(file: &Path) -> String {
    const NAMED: usize = 5;
    let Ok(Owed::Files(owed)) = read_owed(file) else {
        return String::new();
    };
    if owed.is_empty() {
        return String::new();
    }
    let tops: BTreeSet<&str> = owed.iter().filter_map(|p| p.split('/').next()).collect();
    let named: Vec<String> = tops
        .iter()
        .take(NAMED)
        .map(|t| t.replace(char::is_control, "\u{fffd}"))
        .collect();
    let more = match tops.len().saturating_sub(NAMED) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    let whole = if owed.len() > OWED_EACH {
        ", whatever else is in those folders too"
    } else {
        ""
    };
    format!(
        "{} files a restore still owes are left as they are in the copy (in {}{more}{whole}): run \
         the restore again",
        owed.len(),
        named.join(", ")
    )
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
