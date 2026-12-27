//! Recordings in the archive: a recording's sound files (its tracks, and any other sound
//! in its folder) go to the bucket, each under the recording's key as
//! `LIBRARY/PATH (ID-RANDOM)/FILE`, checked as an item's file is; what stays in its folder
//! (its manifest, markers, waveforms, edit lists, mix versions, thumbnail) keeps it listed
//! and drawn, with its facts as they were when it was archived. Never one in use.

use super::Busy;
use crate::recording as rec;
use crate::server::LibraryServer;
use std::path::Path;
use std::time::Duration;

/// The files of the recording in `dir` that go to the bucket when it is archived: its
/// sound files, by their path in it, with their bytes.
pub(crate) fn sound_files(dir: &Path) -> Vec<(String, u64)> {
    rec::files(dir)
        .into_iter()
        .filter(|(f, _)| {
            crate::filekinds::kind_by_name(f.rsplit('/').next().unwrap_or(f)) == "sound"
        })
        .collect()
}

/// Why the recording in `dir` isn't whole now: being made, being fetched, or left so by the
/// desk that made it (`None`: it is).
pub(super) fn unfinished(dir: &Path) -> Option<String> {
    if !dir.join(rec::LOCK).is_file() {
        return None;
    }
    Some(if rec::growing(dir) {
        "being recorded (stop the recording first)".into()
    } else if rec::whole_seconds(dir).is_some() {
        "being fetched (a copy of it coming in)".into()
    } else {
        "left unfinished by its desk (put right shortly): try again then".into()
    })
}

impl LibraryServer {
    /// Why recording `id` (its folder `dir`) is in use now (`None`: it isn't): being made
    /// or fetched, an edit list of it open (on this machine, or held by another), or its
    /// files read within `idle` (a machine following it, a mix of it being exported).
    pub(crate) fn recording_in_use(
        &self,
        id: &str,
        dir: &Path,
        busy: &Busy,
        idle: Duration,
    ) -> Option<String> {
        if let Some(why) = unfinished(dir) {
            return Some(why);
        }
        if let Some(by) = busy.edits.get(id) {
            return Some(format!("an edit list of it is open on {by}"));
        }
        if !rec::locked(dir).is_empty() {
            return Some("an edit list of it is open on this machine".into());
        }
        // (The mark a mirror keeps for the desk on its machine of a list open elsewhere.)
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let f = e.file_name().to_string_lossy().into_owned();
            if rec::edit_held(&f) {
                let name = &f[rec::EDIT_PREFIX.len()..f.len() - rec::EDIT_HELD_SUFFIX.len()];
                if let Some(by) = rec::held_by(dir, name) {
                    return Some(format!("an edit list of it is open on {by}"));
                }
            }
        }
        if let Some(ago) = self.archive.read_ago(id)
            && ago < idle
        {
            return Some(format!(
                "its files were read {} s ago (followed, played, or a mix of it being exported): archived once unread for {} min",
                ago.as_secs(),
                idle.as_secs().div_ceil(60)
            ));
        }
        None
    }
}
