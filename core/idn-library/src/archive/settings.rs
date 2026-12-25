//! The archive's settings: where it is kept, its rule and its limits, and the keys its
//! objects get by them.

use super::ARCHIVE_FOLDER;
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
    /// The rule leaves smaller items in the folder (default 1 MiB).
    pub min_bytes: u64,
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
    /// A fetch of an archived item over the file channel, or a recording's track (the
    /// recording opened), brings it back by itself (on by default): answered
    /// [`RESTORING`](super::RESTORING) until it is back. Off: the fetch is served from a copy fetched first.
    pub restore_on_open: bool,
    /// Items bigger than this many MiB are not brought back by themselves: the open is
    /// refused with [`ARCHIVED`](super::ARCHIVED), for the application to ask first and then restore it
    /// (0, the default: no limit; at most 16 TiB).
    pub restore_on_open_max_mb: u64,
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
            queue_max: 1000,
            retry_min: Duration::from_secs(5),
            retry_max: Duration::from_secs(300),
            delete_tries: 3,
            cache_ranges: 4,
            rule_every: Duration::from_secs(3600),
            stage_keep: Duration::from_secs(3600),
            recording_idle: Duration::from_secs(600),
            restore_on_open: true,
            restore_on_open_max_mb: 0,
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
            "retry_min_s": self.retry_min.as_secs(), "retry_max_s": self.retry_max.as_secs(),
            "delete_tries": self.delete_tries, "cache_ranges": self.cache_ranges,
            "rule_every_s": self.rule_every.as_secs(), "stage_keep_s": self.stage_keep.as_secs(),
            "recording_idle_s": self.recording_idle.as_secs(),
            "restore_on_open": self.restore_on_open,
            "restore_on_open_max_mb": self.restore_on_open_max_mb})
    }

    /// These settings from the environment, for a library a program opens on its own (the
    /// IDN Node's): `IDN_LIBRARY_ARCHIVE_LOCATION` (the storage location's id; not set: no
    /// archive, `None`), `IDN_LIBRARY_ARCHIVE_FOLDER` (the folder in it; default
    /// [`ARCHIVE_FOLDER`], `/`: its top) and `_NAME` (the library's part of the keys); the
    /// rule's `_AFTER_DAYS`, `_RECORDINGS_AFTER_DAYS` and `_MIN_MB`; bringing items back on
    /// open: `_RESTORE_ON_OPEN` (`off`: not) and `_RESTORE_ON_OPEN_MAX_MB`. A number that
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
        s.restore_on_open = idn_common::switches::on("IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN");
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN_MAX_MB")? {
            s.restore_on_open_max_mb = n;
        }
        s.check()?;
        Ok(Some(s))
    }

    /// The key of the item at library path `path` in a library named `name`, `id` its id and
    /// its job's random part ([`crate::server::LibraryServer::free_key`]): `LIBRARY/FOLDER/NAME (ID).EXT`;
    /// of a `recording` (a folder: its name has no ending) `LIBRARY/PATH (ID)`.
    pub(crate) fn key_for(&self, name: &str, path: &str, id: &str, recording: bool) -> String {
        let path = with_id(path, id, recording);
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
        let lib = if !is_path(lib.trim()) {
            "library".to_owned()
        } else {
            lib.trim().to_owned()
        };
        format!("{lib}/{path}")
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
