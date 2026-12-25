//! [`LibraryServer`](super::LibraryServer)'s state, grouped by the work it is for.

use super::uploads::Upload;
use super::{Holds, KeptMeta, Prober};
use crate::proxy::make::{Copies, ThumbMaker};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// What other machines send in: uploads, the recordings' edit lists they hold open, and
/// files put into recordings.
pub(super) struct Inbound {
    pub(super) uploads: Mutex<BTreeMap<String, Upload>>,
    /// The edit lists of recordings open on other machines: by recording's id and list's
    /// name, the machine (its key's fingerprint, its name) and when it last said so.
    pub(super) holds: Mutex<Holds>,
    /// One file put into a recording at a time.
    pub(super) put_turn: Mutex<()>,
}

/// What is known of the files beyond the index: the host's prober and its facts, and the
/// facts [`crate::read_meta`] reads.
pub(crate) struct Known {
    pub(crate) prober: Mutex<Option<Prober>>,
    /// Facts the prober gave, by id: (size, mtime, facts), kept in `facts.json`.
    pub(crate) facts: Mutex<BTreeMap<String, (u64, u64, Value)>>,
    /// IDN Data's facts ([`crate::read_meta`]) as last read, with their file's stamp then
    /// (`None`: no file): read again only once the file changed (read
    /// and parsed whole for every catalog and every item asked for).
    pub(super) meta: Mutex<Option<KeptMeta>>,
}

/// The background work: its stop, its threads, and what it changed and hasn't written.
pub(crate) struct Work {
    pub(crate) stop: Arc<AtomicBool>,
    pub(super) worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The thread that reads the files for their ends and SHA-256s, whether it has files to
    /// read now, and those that couldn't be read, by item: when.
    pub(super) hasher: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(super) hashing: AtomicBool,
    pub(super) hash_failed: Mutex<BTreeMap<String, Instant>>,
    /// The index or the facts changed in the background and aren't written yet; and
    /// when they last were.
    pub(super) index_dirty: AtomicBool,
    pub(super) facts_dirty: AtomicBool,
    pub(super) saved_at: Mutex<Instant>,
    /// Why the index's last write failed (`None`: it didn't), said in the log once.
    pub(super) save_error: Mutex<Option<String>>,
    /// Why the library's folder can't be looked at again now, said in the log once.
    pub(super) folder_error: Mutex<Option<String>>,
    /// As if FFmpeg's programs were not on this machine.
    #[cfg(test)]
    pub(super) no_programs: AtomicBool,
}

/// Preview copies made here.
pub(super) struct PreviewCopies {
    /// Preview copies made here
    /// ([`make_previews`](super::LibraryServer::make_previews)): the videos to look at
    /// (from the first time it is turned on), whether it is on, the plan to be made again
    /// (the settings changed), why it waits (a program missing), and its thread.
    pub(super) copies: OnceLock<Arc<Copies>>,
    pub(super) previews_on: AtomicBool,
    pub(super) previews_replan: AtomicBool,
    pub(super) previews_waiting: Mutex<Option<String>>,
    pub(super) previews_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Thumbnails made here.
pub(super) struct Thumbs {
    /// Thumbnails made here
    /// ([`make_thumbnails`](super::LibraryServer::make_thumbnails)): whether it is on,
    /// whether it has been in this run (`idn.library.thumb` answered here), the programs
    /// to be looked for again now, why it waits (a program missing), and a stand-in for
    /// ffmpeg (tests).
    pub(super) thumbs_on: AtomicBool,
    pub(super) thumbs_served: AtomicBool,
    pub(super) thumbs_recheck: AtomicBool,
    pub(super) thumbs_waiting: Mutex<Option<String>>,
    pub(super) thumb_maker: Mutex<Option<ThumbMaker>>,
}

/// Play links served here.
pub(super) struct PlayLinks {
    /// Play links served here ([`serve_links`](super::LibraryServer::serve_links)), and
    /// their server's thread.
    pub(super) links: Mutex<Option<Arc<crate::links::Links>>>,
    pub(super) links_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}
