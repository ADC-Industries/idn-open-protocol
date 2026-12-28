//! The archive's settings: where it is kept, its rules and its limits, and the keys its
//! objects get by them.

use super::ARCHIVE_FOLDER;
use crate::filekinds::KINDS;
use crate::index::ObjectPlace;
use idn_rclone::path::is_path;
use serde_json::{Value, json};
use std::time::Duration;

/// Where a library's archive is kept and its rule ([`crate::server::LibraryServer::set_archive`]). The
/// location's address, sign-in and speed limit are its own.
#[derive(Clone, Debug)]
pub struct ArchiveSettings {
    /// The storage location's id.
    pub location: String,
    /// The folder in it (default [`ARCHIVE_FOLDER`]; "": its top).
    pub folder: String,
    /// The library's part of the keys ("": the library's name).
    pub library: String,
    /// The rule: items not read and not changed for this many days are archived
    /// (0, the default: the rule is off; at most 3650). Recordings by their own days.
    pub after_days: u32,
    /// The rule for recordings: their sound files archived once not read and not changed
    /// for this many days (0, the default: the rule never archives a recording; at most
    /// 3650).
    pub recordings_after_days: u32,
    /// The rules that archive items leave smaller ones in the folder (default 1 MiB). A copy is
    /// sent of any.
    pub min_bytes: u64,
    /// A copy of each item is sent to the bucket this many minutes after it came in or last
    /// changed, its file kept (0, the default: never by itself; at most 525 600, a year).
    pub copy_after_min: u32,
    /// The kinds of item `copy_after_min` sends (default [`crate::filekinds::KINDS`]: all but
    /// `recording`; a recording only once it is whole and unread for `recording_idle`).
    pub copy_kinds: Vec<String>,
    /// While the library's disk has fewer GiB free than this, items in both places are
    /// archived, the longest unread first, until it has (0, the default: never; at most
    /// 1 048 576).
    pub free_min_gb: u32,
    /// The most jobs waiting (default 1000; 1 to 100 000).
    pub queue_max: usize,
    /// The first wait after the bucket didn't answer, doubling up to `retry_max`
    /// (defaults 5 s and 5 min). A wait ends early once the location has another address or
    /// sign-in, or, `retry_min` after the try, once it is seen working.
    pub retry_min: Duration,
    pub retry_max: Duration,
    /// How many times a delete the bucket refuses is tried before the object is left
    /// there (default 3; 1 to 100).
    pub delete_tries: u32,
    /// Ranges of an archived item kept in memory for reads, each at most
    /// [`crate::proxy::CHUNK`] (default 4; 1 to 64).
    pub cache_ranges: usize,
    /// How often the rule looks for items to archive (default 1 h; 1 min to 1 day).
    pub rule_every: Duration,
    /// How long a copy fetched to be served over the file channel is kept after its last
    /// use (default 1 h; 1 min to 7 days).
    pub stage_keep: Duration,
    /// How long a recording's files must have gone unread (no machine following it, no
    /// mix of it being exported) before it is archived (default 10 min; 1 min to 1 day).
    pub recording_idle: Duration,
    /// How long a recording's changed markers, manifest, edit lists and mix versions must have
    /// stayed as they are before they are sent to the bucket again, its sound being there
    /// (default 60 s; at most 1 day).
    pub small_files_after: Duration,
    /// A fetch of an archived item over the file channel, or a recording's track (the
    /// recording opened), brings it back by itself (on by default): answered
    /// [`RESTORING`](super::RESTORING) until it is back. Off: the fetch is served from a copy fetched first.
    pub restore_on_open: bool,
    /// Items bigger than this many MiB are not brought back by themselves: the open is
    /// refused with [`ARCHIVED`](super::ARCHIVED), for the application to ask first and then restore it
    /// (0, the default: no limit; at most 16 TiB).
    pub restore_on_open_max_mb: u64,
    /// A restore keeps the item's object, the item in both places then, where the call doesn't
    /// say (off by default: the object is deleted). Also of a restore an open starts by itself.
    pub keep_copy_on_restore: bool,
    /// Before the file of an item in both places is removed its SHA-256 is worked out again,
    /// always (on, the default), or only when its size or time isn't what was sent (off).
    pub verify_before_drop: bool,
    /// The file of an item whose copy could be checked by its size alone is not removed (on by
    /// default).
    pub drop_needs_content_check: bool,
    /// How long an item's file must have gone unread through the library (played by a link,
    /// fetched) before it is archived (default 60 s; at most 1 day).
    pub drop_idle: Duration,
}

impl Default for ArchiveSettings {
    fn default() -> ArchiveSettings {
        ArchiveSettings {
            location: String::new(),
            folder: ARCHIVE_FOLDER.to_owned(),
            library: String::new(),
            after_days: 0,
            recordings_after_days: 0,
            min_bytes: 1 << 20,
            copy_after_min: 0,
            copy_kinds: KINDS.map(str::to_owned).to_vec(),
            free_min_gb: 0,
            queue_max: 1000,
            retry_min: Duration::from_secs(5),
            retry_max: Duration::from_secs(300),
            delete_tries: 3,
            cache_ranges: 4,
            rule_every: Duration::from_secs(3600),
            stage_keep: Duration::from_secs(3600),
            recording_idle: Duration::from_secs(600),
            small_files_after: Duration::from_secs(60),
            restore_on_open: true,
            restore_on_open_max_mb: 0,
            keep_copy_on_restore: false,
            verify_before_drop: true,
            drop_needs_content_check: true,
            drop_idle: Duration::from_secs(60),
        }
    }
}

impl ArchiveSettings {
    /// Whether the settings can be used: a location named, its folder a plain path, each
    /// limit in its bounds. The refusal names the setting. (Whether the machine has the
    /// location isn't asked: it may be added later.)
    pub fn check(&self) -> Result<(), String> {
        if self.location.trim().is_empty() {
            return Err("archive: location: a storage location's id is needed".into());
        }
        self.check_limits()
    }

    /// Each limit in its bounds (the location not looked at).
    pub(crate) fn check_limits(&self) -> Result<(), String> {
        let within = |what: &str, n: u64, lo: u64, hi: u64| {
            if (lo..=hi).contains(&n) {
                Ok(())
            } else {
                Err(format!("archive: {what}: {lo} to {hi}"))
            }
        };
        if self.library.chars().any(char::is_control) {
            return Err("archive: library: no control characters".into());
        }
        let folder = self.folder.trim().trim_matches('/');
        if folder.chars().any(char::is_control) || !(folder.is_empty() || is_path(folder)) {
            return Err(
                "archive: folder: names joined by /, none empty, . or .., with no \\ in them"
                    .into(),
            );
        }
        within("after_days", u64::from(self.after_days), 0, 3650)?;
        within(
            "recordings_after_days",
            u64::from(self.recordings_after_days),
            0,
            3650,
        )?;
        within("min_bytes", self.min_bytes, 0, 1 << 40)?;
        within("copy_after_min", u64::from(self.copy_after_min), 0, 525_600)?;
        within("free_min_gb", u64::from(self.free_min_gb), 0, 1 << 20)?;
        let known = |k: &String| k == crate::recording::KIND || KINDS.contains(&k.as_str());
        if let Some(k) = self.copy_kinds.iter().find(|k| !known(k)) {
            return Err(format!(
                "archive: copy_kinds: {k:?}: of {}, {}",
                KINDS.join(", "),
                crate::recording::KIND
            ));
        }
        within("queue_max", self.queue_max as u64, 1, 100_000)?;
        within("retry_min (seconds)", self.retry_min.as_secs(), 1, 3600)?;
        within(
            "retry_max (seconds)",
            self.retry_max.as_secs(),
            self.retry_min.as_secs(),
            86_400,
        )?;
        within("delete_tries", u64::from(self.delete_tries), 1, 100)?;
        within("cache_ranges", self.cache_ranges as u64, 1, 64)?;
        within(
            "rule_every (seconds)",
            self.rule_every.as_secs(),
            60,
            86_400,
        )?;
        within(
            "stage_keep (seconds)",
            self.stage_keep.as_secs(),
            60,
            7 * 86_400,
        )?;
        within(
            "recording_idle (seconds)",
            self.recording_idle.as_secs(),
            60,
            86_400,
        )?;
        within(
            "small_files_after (seconds)",
            self.small_files_after.as_secs(),
            0,
            86_400,
        )?;
        within("drop_idle (seconds)", self.drop_idle.as_secs(), 0, 86_400)?;
        within(
            "restore_on_open_max_mb",
            self.restore_on_open_max_mb,
            0,
            1 << 24,
        )?;
        Ok(())
    }

    /// Where they put the archive's objects.
    pub(super) fn place(&self) -> ObjectPlace {
        let folder = self.folder.trim().trim_matches('/');
        (self.location.trim().to_owned(), folder.to_owned())
    }

    /// As the library says them: `{"location", "folder", …the rule and the limits}`.
    pub fn to_json(&self) -> Value {
        json!({"location": self.location, "folder": self.folder, "library": self.library,
            "after_days": self.after_days,
            "recordings_after_days": self.recordings_after_days,
            "min_bytes": self.min_bytes, "queue_max": self.queue_max,
            "copy_after_min": self.copy_after_min, "copy_kinds": self.copy_kinds,
            "free_min_gb": self.free_min_gb,
            "retry_min_s": self.retry_min.as_secs(), "retry_max_s": self.retry_max.as_secs(),
            "delete_tries": self.delete_tries, "cache_ranges": self.cache_ranges,
            "rule_every_s": self.rule_every.as_secs(), "stage_keep_s": self.stage_keep.as_secs(),
            "recording_idle_s": self.recording_idle.as_secs(),
            "small_files_after_s": self.small_files_after.as_secs(),
            "restore_on_open": self.restore_on_open,
            "restore_on_open_max_mb": self.restore_on_open_max_mb,
            "keep_copy_on_restore": self.keep_copy_on_restore,
            "verify_before_drop": self.verify_before_drop,
            "drop_needs_content_check": self.drop_needs_content_check,
            "drop_idle_s": self.drop_idle.as_secs()})
    }

    /// These settings from the environment, for a library a program opens on its own (the
    /// IDN Node's): `IDN_LIBRARY_ARCHIVE_LOCATION` (the storage location's id; not set: no
    /// archive, `None`), `IDN_LIBRARY_ARCHIVE_FOLDER` (the folder in it; default
    /// [`ARCHIVE_FOLDER`], `/`: its top) and `_NAME` (the library's part of the keys); the
    /// rules' `_AFTER_DAYS`, `_RECORDINGS_AFTER_DAYS`, `_MIN_MB`, `_COPY_AFTER_MIN`,
    /// `_COPY_KINDS` (joined by commas) and `_FREE_MIN_GB`; bringing items back on
    /// open: `_RESTORE_ON_OPEN` (`off`: not) and `_RESTORE_ON_OPEN_MAX_MB`; items in both
    /// places: `_KEEP_COPY_ON_RESTORE` (`on`), `_VERIFY_BEFORE_DROP` (`off`: not),
    /// `_DROP_NEEDS_CONTENT_CHECK` (`off`: not) and `_DROP_IDLE_S`; a recording's small files
    /// sent again: `_SMALL_FILES_AFTER_S`. A number that
    /// can't be read is refused naming its variable; the rest is checked by
    /// [`check`](Self::check).
    pub fn from_env() -> Result<Option<ArchiveSettings>, String> {
        let var = idn_common::switches::value;
        let text = |name: &str| var(name).map(|v| v.trim().to_owned());
        let number = |name: &str| -> Result<Option<u64>, String> {
            text(name)
                .map(|v| {
                    v.parse::<u64>()
                        .map_err(|_| format!("{name}: a whole number, not {v:?}"))
                })
                .transpose()
        };
        let Some(location) = text("IDN_LIBRARY_ARCHIVE_LOCATION").filter(|l| !l.is_empty()) else {
            return Ok(None);
        };
        let mut s = ArchiveSettings {
            location,
            ..Default::default()
        };
        if let Some(folder) = text("IDN_LIBRARY_ARCHIVE_FOLDER") {
            s.folder = folder;
        }
        s.library = text("IDN_LIBRARY_ARCHIVE_NAME").unwrap_or_default();
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_AFTER_DAYS")? {
            s.after_days = u32::try_from(n).unwrap_or(u32::MAX);
        }
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_RECORDINGS_AFTER_DAYS")? {
            s.recordings_after_days = u32::try_from(n).unwrap_or(u32::MAX);
        }
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_MIN_MB")? {
            s.min_bytes = n.saturating_mul(1 << 20);
        }
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_COPY_AFTER_MIN")? {
            s.copy_after_min = u32::try_from(n).unwrap_or(u32::MAX);
        }
        if let Some(kinds) = text("IDN_LIBRARY_ARCHIVE_COPY_KINDS") {
            let kinds = kinds.split(',').map(str::trim).filter(|k| !k.is_empty());
            s.copy_kinds = kinds.map(str::to_owned).collect();
        }
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_FREE_MIN_GB")? {
            s.free_min_gb = u32::try_from(n).unwrap_or(u32::MAX);
        }
        s.restore_on_open = idn_common::switches::on("IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN");
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN_MAX_MB")? {
            s.restore_on_open_max_mb = n;
        }
        s.keep_copy_on_restore =
            idn_common::switches::on("IDN_LIBRARY_ARCHIVE_KEEP_COPY_ON_RESTORE");
        s.verify_before_drop = idn_common::switches::on("IDN_LIBRARY_ARCHIVE_VERIFY_BEFORE_DROP");
        s.drop_needs_content_check =
            idn_common::switches::on("IDN_LIBRARY_ARCHIVE_DROP_NEEDS_CONTENT_CHECK");
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_DROP_IDLE_S")? {
            s.drop_idle = Duration::from_secs(n);
        }
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_SMALL_FILES_AFTER_S")? {
            s.small_files_after = Duration::from_secs(n);
        }
        s.check()?;
        Ok(Some(s))
    }

    /// The key of the item at library path `path` in a library named `name`, `id` its id and
    /// its job's random part ([`crate::server::LibraryServer::free_key`]): `LIBRARY/FOLDER/NAME (ID).EXT`;
    /// of a `recording` (a folder: its name has no ending) `LIBRARY/PATH (ID)`.
    pub(crate) fn key_for(&self, name: &str, path: &str, id: &str, recording: bool) -> String {
        let path = with_id(path, id, recording);
        format!("{}/{path}", self.library_folder(name))
    }

    /// The folder in the archive's of a library named `name`, unless the settings name another
    /// ([`library`](Self::library)).
    pub(crate) fn library_folder(&self, name: &str) -> String {
        let lib = if self.library.trim().is_empty() {
            name
        } else {
            self.library.trim()
        };
        let lib: String = lib
            .chars()
            .map(|c| {
                if c == '/' || c == '\\' || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        if !is_path(lib.trim()) {
            "library".to_owned()
        } else {
            lib.trim().to_owned()
        }
    }
}

/// The longest an object's own name may be (bytes): a folder or a share takes 255, some of
/// it left for what a store adds while it writes.
const OBJECT_NAME_MOST: usize = 230;
/// The longest a file's ending is (bytes) to be kept after the id: more isn't one.
const ENDING_MOST: usize = 16;

/// Library path `path` with ` (ID)` in its name: before its ending, or after a
/// `folder`'s whole name. A name too long for that is cut short, never the id.
fn with_id(path: &str, id: &str, folder: bool) -> String {
    let (dir, name) = match path.rsplit_once('/') {
        Some((d, n)) => (format!("{d}/"), n),
        None => (String::new(), path),
    };
    let (stem, ending) = match name.rsplit_once('.') {
        Some((s, e)) if !folder && !s.is_empty() && e.len() <= ENDING_MOST => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let tail = format!(" ({id}){ending}");
    let mut most = OBJECT_NAME_MOST.saturating_sub(tail.len()).min(stem.len());
    while !stem.is_char_boundary(most) {
        most -= 1;
    }
    format!("{dir}{}{tail}", &stem[..most])
}
