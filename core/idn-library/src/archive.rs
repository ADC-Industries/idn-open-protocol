//! The library's archive tier (idn-extensions.md §E.12.11): an item's bytes moved into a
//! bucket and gone from the library's folder, its catalog entry kept (`archived`, its size
//! and SHA-256 as they were) with its small files beside it (thumbnail, preview copy, the
//! prober's facts). The folder stays the working store.
//!
//! - **The store** ([`ArchiveStore`]): an S3-compatible store reached directly, a
//!   folder (on this machine, or on a share mounted on it) written directly
//!   ([`idn_rclone::FolderStore`], no rclone program), or a Google Drive or an SMB share
//!   reached through rclone on this machine ([`idn_rclone::ServeS3`]), the files kept there
//!   as plain files under their paths. rclone is started on the archive's thread, not as
//!   the library opens; until it answers (and while a folder's share isn't mounted, or the
//!   folder isn't there) the archive waits as for any bucket that doesn't answer.
//! - **Where**: the object's key is `PREFIX/LIBRARY/FOLDER/NAME (ID).EXT` (the item's path
//!   in the library when it was archived, and its id), the file as it is: the bucket is
//!   readable without IDN, and an item archived from a place another was archived from
//!   before never takes that one's object. The key is kept with the item: a move in the
//!   library leaves the object where it is. A recording's sound files go each under
//!   `PREFIX/LIBRARY/PATH (ID)/FILE`.
//! - **Reading**: a play link or a ranged read streams from the bucket through the
//!   library, ranges of at most [`crate::proxy::CHUNK`] fetched as asked with a small
//!   cache read ahead ([`ArchivedSource`]). A fetch over the file channel (a recording's
//!   track fetched: the recording opened) brings the item back by itself
//!   ([`ArchiveSettings::restore_on_open`]): it is answered [`RESTORING`] with how far it
//!   is until it is back; with that off, it is served from a copy fetched first (a slower
//!   start). What needs the file itself (a replace, a merge, a desk playing it from the
//!   folder: [`LibraryServer::local_path`]) is refused with [`ARCHIVED`] until it is
//!   restored ([`LibraryServer::archive_restore`]).
//! - **What moves**: what is asked (`archive`, one item or a folder), and with the rule on
//!   ([`ArchiveSettings::after_days`], [`ArchiveSettings::recordings_after_days`]) the
//!   items not read and not changed for that many days, at least
//!   [`ArchiveSettings::min_bytes`] big, not pinned, held by no program. Of a recording (a
//!   folder of tracks) its sound files move; its manifest, markers, waveforms, edit lists
//!   and other small files stay, so it still lists and draws. Never an item of an indexed
//!   folder, an item whose new bytes are coming in, or a recording in use (being made or
//!   fetched, an edit list of it open, its files read lately: followed, played, or a mix
//!   of it being exported).
//! - **Safely**: the file's SHA-256 is worked out again and checked against the index's
//!   before it is sent; the object's size is checked after; only then is the file
//!   removed. One job at a time, a bounded queue, an optional speed limit; a bucket that
//!   doesn't answer is waited for (back-off) and said in the status.
//! - **Deletes**: an archived item deleted goes into the trash as any item (no file to
//!   move); once its days there are up its object is deleted. A delete the bucket refuses
//!   (versions kept, a locked object) is tried [`ArchiveSettings::delete_tries`] times,
//!   counted and said once, then left.
//!
//! Events on the changes feed: `archived`, `restored` (the item's entry changed),
//! `archive_progress`, `restore_progress` (`{"done", "total"}`, a recording's over all its
//! files) and `archive_failed` (`{"what": "archive"|"restore", "error"}`).

mod recordings;
mod remote;

use crate::index::{self, Archived, Entry};
use crate::server::{Caller, LibraryServer, refuse_unknown_fields};
use crate::{Item, Library, META_DIR, kinds};
use idn_common::sync::LockOk as _;
use idn_open_protocol::channel::Peer;
use idn_web::Response;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

/// What a call that needs an archived item's file here is refused with (then why).
pub const ARCHIVED: &str = "archived";
/// What a read of an archived item says while the bucket doesn't answer (then why).
pub const BUCKET_UNREACHABLE: &str = "bucket unreachable";
/// What a read that brought an archived item back by itself is answered while it comes
/// back: `restoring: DONE of TOTAL bytes …` ([`restoring_progress`]). Ask again shortly.
pub const RESTORING: &str = "restoring";
/// Where the archive keeps its files in the library's [`META_DIR`]: copies being fetched
/// back (`restore/`), copies fetched to be served over the file channel (`stage/`) and
/// rclone's work folder for a store reached through it (`rclone/`; none for a folder).
pub const ARCHIVE_DIR: &str = "archive";
/// The bucket of a [`ArchiveStore::Remote`] unless the settings name one: the folder the
/// files go into at the destination.
pub const REMOTE_BUCKET: &str = "idn-library";

/// The refusal for a call that needs an archived item's file here.
pub(crate) fn archived_refusal() -> String {
    format!("{ARCHIVED}: its bytes are in the library's bucket (restore it first)")
}

/// How far a restore is, as a [`RESTORING`] answer says it: (bytes back, of how many).
/// `None` for any other text.
pub fn restoring_progress(answer: &str) -> Option<(u64, u64)> {
    let rest = answer.strip_prefix(RESTORING)?.strip_prefix(": ")?;
    let mut words = rest.split(' ');
    let done = words.next()?.parse().ok()?;
    if words.next()? != "of" {
        return None;
    }
    let total = words.next()?.parse().ok()?;
    Some((done, total))
}

/// The type an object is sent with, by its file's name: what the library knows of its
/// kind (a store answers a plain read of it so, and a browser opening it plays it); ""
/// when it doesn't know (the store's own default).
pub(crate) fn object_type(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mpg" | "mpeg" => "video/mpeg",
        "ts" => "video/mp2t",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "svg" => "image/svg+xml",
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "aif" | "aiff" => "audio/aiff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "txt" | "srt" => "text/plain",
        "vtt" => "text/vtt",
        "zip" => "application/zip",
        _ => "",
    }
}

// ---------------------------------------------------------------------------------------
// Settings.

/// Where the archive's bucket is ([`ArchiveSettings::store`]). Its `Debug` never shows a
/// sign-in (a secret key, a password, a Drive's token).
#[derive(Clone)]
pub enum ArchiveStore {
    /// An S3-compatible store reached directly (AWS, Garage, MinIO, Wasabi…).
    S3 {
        /// The store's address: `https://s3.eu-west-1.amazonaws.com`, `http://garage:3900`.
        endpoint: String,
        /// The region requests are signed for (default `us-east-1`).
        region: String,
        bucket: String,
        access_key: String,
        secret_key: String,
        /// The bucket in the path (default), else in the host name.
        path_style: bool,
        /// A PEM file of an authority to trust for the endpoint beside the web's own.
        ca: Option<PathBuf>,
    },
    /// A Google Drive or an SMB share, reached through rclone on this machine
    /// ([`idn_rclone::ServeS3`]), or a folder (on this machine, or on a share mounted on
    /// it: its `mount` named, so nothing is written while that share is down), written
    /// directly with no rclone program ([`idn_rclone::FolderStore`]). The files land in a
    /// folder named `bucket` at the destination, under their keys as plain files.
    Remote {
        remote: idn_rclone::Remote,
        /// The folder at the destination the files go into (default [`REMOTE_BUCKET`];
        /// a bucket's name: 3 to 63 of `a-z 0-9 . -`).
        bucket: String,
    },
}

impl Default for ArchiveStore {
    fn default() -> ArchiveStore {
        ArchiveStore::S3 {
            endpoint: String::new(),
            region: "us-east-1".into(),
            bucket: String::new(),
            access_key: String::new(),
            secret_key: String::new(),
            path_style: true,
            ca: None,
        }
    }
}

/// (No sign-in is shown: a remote as [`idn_rclone::Remote::public_json`] says it.)
impl fmt::Debug for ArchiveStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArchiveStore::S3 {
                endpoint,
                region,
                bucket,
                access_key,
                path_style,
                ca,
                ..
            } => f
                .debug_struct("S3")
                .field("endpoint", endpoint)
                .field("region", region)
                .field("bucket", bucket)
                .field("access_key", access_key)
                .field("secret_key", &"…")
                .field("path_style", path_style)
                .field("ca", ca)
                .finish(),
            ArchiveStore::Remote { remote, bucket } => f
                .debug_struct("Remote")
                .field("remote", &remote.public_json().to_string())
                .field("bucket", bucket)
                .finish(),
        }
    }
}

impl ArchiveStore {
    /// Its kind as the settings say it: `s3` or `remote`.
    pub fn kind(&self) -> &'static str {
        match self {
            ArchiveStore::S3 { .. } => "s3",
            ArchiveStore::Remote { .. } => "remote",
        }
    }

    /// Its bucket's name.
    pub fn bucket(&self) -> &str {
        match self {
            ArchiveStore::S3 { bucket, .. } | ArchiveStore::Remote { bucket, .. } => bucket.trim(),
        }
    }

    /// `text` (an error about the store) without its sign-in.
    pub(crate) fn hide(&self, text: &str) -> String {
        match self {
            ArchiveStore::S3 { secret_key, .. } if secret_key.chars().count() >= 6 => {
                text.replace(secret_key.as_str(), "***")
            }
            ArchiveStore::S3 { .. } => text.to_owned(),
            ArchiveStore::Remote { remote, .. } => remote.hide(text),
        }
    }

    /// The object store client's settings, for the S3 kind (each call at most `timeout`).
    pub(crate) fn s3(&self, timeout: Duration) -> Option<idn_s3::Settings> {
        match self {
            ArchiveStore::S3 {
                endpoint,
                region,
                bucket,
                access_key,
                secret_key,
                path_style,
                ca,
            } => Some(idn_s3::Settings {
                endpoint: endpoint.trim().to_owned(),
                region: region.trim().to_owned(),
                bucket: bucket.trim().to_owned(),
                access_key: access_key.trim().to_owned(),
                secret_key: secret_key.clone(),
                path_style: *path_style,
                ca: ca.clone(),
                timeout,
                ..Default::default()
            }),
            ArchiveStore::Remote { .. } => None,
        }
    }

    /// Whether it can be used (nothing is reached): an S3 store's address, bucket, keys,
    /// region and authority's file; a remote's kind (a Google Drive, an SMB share or a
    /// folder), its settings and its bucket's name. The refusal never carries a sign-in.
    pub fn check(&self) -> Result<(), String> {
        match self {
            ArchiveStore::S3 { ca, .. } => {
                if let Some(ca) = ca
                    && !ca.is_file()
                {
                    return Err(format!(
                        "archive: ca: {}: no such file (the authority's PEM file)",
                        ca.display()
                    ));
                }
                // (The client checks the address, the bucket's name, the keys and the
                // region; its refusals never carry a key.)
                let s = self.s3(Duration::from_secs(30)).unwrap_or_default();
                idn_s3::Client::new(s)
                    .map(drop)
                    .map_err(|e| self.hide(&format!("archive: {e}")))
            }
            ArchiveStore::Remote { remote, bucket } => {
                if !matches!(remote.kind(), "drive" | "smb" | "folder") {
                    return Err(format!(
                        "archive: remote: a Google Drive, an SMB share or a folder, not {} (an S3 store is reached directly: the s3 store)",
                        remote.kind()
                    ));
                }
                remote
                    .check()
                    .map_err(|e| self.hide(&format!("archive: remote: {e}")))?;
                // (The name as a bucket's: the same rules for every kind.)
                idn_s3::Client::new(idn_s3::Settings {
                    endpoint: "http://127.0.0.1:1".into(),
                    bucket: bucket.trim().to_owned(),
                    access_key: "check".into(),
                    secret_key: "check".into(),
                    ..Default::default()
                })
                .map(drop)
                .map_err(|e| format!("archive: bucket: {e}"))
            }
        }
    }

    /// As the library says it (no sign-in): `{"store": "s3", "endpoint", "region",
    /// "bucket", "access_key", "secret_key_set", "path_style", "ca"}` or `{"store":
    /// "remote", "remote": {its public form}, "bucket"}`.
    pub fn to_json(&self) -> Value {
        match self {
            ArchiveStore::S3 {
                endpoint,
                region,
                bucket,
                access_key,
                secret_key,
                path_style,
                ca,
            } => json!({"store": "s3", "endpoint": endpoint, "region": region,
                "bucket": bucket, "access_key": access_key,
                "secret_key_set": !secret_key.is_empty(), "path_style": path_style,
                "ca": ca.as_ref().map(|c| c.to_string_lossy().into_owned())}),
            ArchiveStore::Remote { remote, bucket } => {
                json!({"store": "remote", "remote": remote.public_json(), "bucket": bucket})
            }
        }
    }
}

/// A library's bucket and its archive rule ([`LibraryServer::set_archive`]). Its `Debug`
/// never shows a sign-in, nor does anything the library says or logs.
#[derive(Clone, Debug)]
pub struct ArchiveSettings {
    /// Where the bucket is.
    pub store: ArchiveStore,
    /// The keys' first part ("" none; `/` at either end left off).
    pub prefix: String,
    /// The library's part of the keys ("": the library's name).
    pub library: String,
    /// The longest one call to the bucket may take (default 30 s; 1 s to 1 h): a read of
    /// an archived item while the bucket doesn't answer fails after this, never hangs.
    pub timeout: Duration,
    /// The rule: items not read and not changed for this many days are archived
    /// (0, the default: the rule is off; at most 3650). Recordings by their own days.
    pub after_days: u32,
    /// The rule for recordings: their sound files archived once not read and not changed
    /// for this many days (0, the default: the rule never archives a recording; at most
    /// 3650).
    pub recordings_after_days: u32,
    /// The rule leaves smaller items in the folder (default 1 MiB).
    pub min_bytes: u64,
    /// The most bytes a second an archive or restore moves (`None`, the default: as fast
    /// as it goes; at least 64 KiB).
    pub rate: Option<u64>,
    /// The most jobs waiting (default 1000; 1 to 100 000).
    pub queue_max: usize,
    /// The first wait after the bucket didn't answer, doubling up to `retry_max`
    /// (defaults 5 s and 5 min).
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
    /// [`RESTORING`] until it is back. Off: the fetch is served from a copy fetched first.
    pub restore_on_open: bool,
    /// Items bigger than this many MiB are not brought back by themselves: the open is
    /// refused with [`ARCHIVED`], for the application to ask first and then restore it
    /// (0, the default: no limit; at most 16 TiB).
    pub restore_on_open_max_mb: u64,
}

impl Default for ArchiveSettings {
    fn default() -> ArchiveSettings {
        ArchiveSettings {
            store: ArchiveStore::default(),
            prefix: String::new(),
            library: String::new(),
            timeout: Duration::from_secs(30),
            after_days: 0,
            recordings_after_days: 0,
            min_bytes: 1 << 20,
            rate: None,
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
    /// Whether the settings can be used: the store's ([`ArchiveStore::check`]) and each
    /// limit in its bounds. The refusal names the setting, never a sign-in.
    pub fn check(&self) -> Result<(), String> {
        self.check_limits()?;
        self.store.check()
    }

    /// Each limit in its bounds (the store not looked at).
    pub(crate) fn check_limits(&self) -> Result<(), String> {
        let within = |what: &str, n: u64, lo: u64, hi: u64| {
            if (lo..=hi).contains(&n) {
                Ok(())
            } else {
                Err(format!("archive: {what}: {lo} to {hi}"))
            }
        };
        if self.prefix.chars().any(char::is_control) || self.library.chars().any(char::is_control) {
            return Err("archive: prefix and library: no control characters".into());
        }
        within("after_days", u64::from(self.after_days), 0, 3650)?;
        within(
            "recordings_after_days",
            u64::from(self.recordings_after_days),
            0,
            3650,
        )?;
        within("min_bytes", self.min_bytes, 0, 1 << 40)?;
        if let Some(r) = self.rate {
            within("rate (bytes a second)", r, 64 * 1024, 1 << 40)?;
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
        within("timeout (seconds)", self.timeout.as_secs(), 1, 3600)?;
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

    /// As the library says them (no sign-in: an S3 store's secret key only as whether one
    /// is set, a remote's as [`idn_rclone::Remote::public_json`]): the store's fields
    /// ([`ArchiveStore::to_json`]) and the limits.
    pub fn to_json(&self) -> Value {
        let mut v = self.store.to_json();
        let limits = json!({"prefix": self.prefix, "library": self.library,
            "timeout_s": self.timeout.as_secs(), "after_days": self.after_days,
            "recordings_after_days": self.recordings_after_days,
            "min_bytes": self.min_bytes, "rate": self.rate, "queue_max": self.queue_max,
            "retry_min_s": self.retry_min.as_secs(), "retry_max_s": self.retry_max.as_secs(),
            "delete_tries": self.delete_tries, "cache_ranges": self.cache_ranges,
            "rule_every_s": self.rule_every.as_secs(), "stage_keep_s": self.stage_keep.as_secs(),
            "recording_idle_s": self.recording_idle.as_secs(),
            "restore_on_open": self.restore_on_open,
            "restore_on_open_max_mb": self.restore_on_open_max_mb});
        if let (Some(o), Value::Object(l)) = (v.as_object_mut(), limits) {
            o.extend(l);
        }
        v
    }

    /// These settings from the environment, for a library a program opens on its own (the
    /// IDN Node's). The store: `IDN_LIBRARY_ARCHIVE_STORE` `s3` (the default when
    /// `IDN_LIBRARY_S3_ENDPOINT` is set) or `remote` (the default when only
    /// `IDN_LIBRARY_ARCHIVE_REMOTE` is set); neither set: no bucket, `None`.
    /// - `s3`: `IDN_LIBRARY_S3_ENDPOINT`, `_REGION`, `_BUCKET`, `_ACCESS_KEY`,
    ///   `_SECRET_KEY`, `_PATH_STYLE` (`off`: the bucket's own host name), `_CA`;
    /// - `remote`: `IDN_LIBRARY_ARCHIVE_REMOTE` (the destination as
    ///   [`idn_rclone::Remote::from_json`] reads it: a Google Drive, an SMB share or a
    ///   folder, a folder needing no rclone program) and `IDN_LIBRARY_ARCHIVE_BUCKET` (the folder there; default
    ///   [`REMOTE_BUCKET`]).
    ///
    /// For both: `IDN_LIBRARY_S3_PREFIX`, `_NAME` (the library's part of the keys),
    /// `_TIMEOUT_S`; the rule's `IDN_LIBRARY_ARCHIVE_AFTER_DAYS`,
    /// `_RECORDINGS_AFTER_DAYS`, `_MIN_MB` and `_RATE` (bytes a second); bringing items
    /// back on open: `IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN` (`off`: not) and
    /// `_RESTORE_ON_OPEN_MAX_MB`. A number that can't be read is refused naming its
    /// variable; the rest is checked by [`check`](Self::check).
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
        let endpoint = text("IDN_LIBRARY_S3_ENDPOINT").filter(|e| !e.is_empty());
        // (The destination's JSON holds its sign-in: never repeated in a refusal.)
        let remote = var("IDN_LIBRARY_ARCHIVE_REMOTE").filter(|r| !r.trim().is_empty());
        let kind = match text("IDN_LIBRARY_ARCHIVE_STORE").filter(|k| !k.is_empty()) {
            Some(k) => k.to_ascii_lowercase(),
            None if endpoint.is_some() => "s3".to_owned(),
            None if remote.is_some() => "remote".to_owned(),
            None => return Ok(None),
        };
        let store = match kind.as_str() {
            "s3" => {
                let Some(endpoint) = endpoint else {
                    return Err(
                        "IDN_LIBRARY_ARCHIVE_STORE s3: IDN_LIBRARY_S3_ENDPOINT is needed".into(),
                    );
                };
                let path_style = if var("IDN_LIBRARY_S3_PATH_STYLE").is_some() {
                    idn_common::switches::on("IDN_LIBRARY_S3_PATH_STYLE")
                } else {
                    true
                };
                ArchiveStore::S3 {
                    endpoint,
                    region: text("IDN_LIBRARY_S3_REGION")
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| "us-east-1".into()),
                    bucket: text("IDN_LIBRARY_S3_BUCKET").unwrap_or_default(),
                    access_key: text("IDN_LIBRARY_S3_ACCESS_KEY").unwrap_or_default(),
                    secret_key: text("IDN_LIBRARY_S3_SECRET_KEY").unwrap_or_default(),
                    path_style,
                    ca: text("IDN_LIBRARY_S3_CA")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from),
                }
            }
            "remote" => {
                let Some(r) = remote else {
                    return Err("IDN_LIBRARY_ARCHIVE_STORE remote: IDN_LIBRARY_ARCHIVE_REMOTE is needed (the destination's JSON)".into());
                };
                let v: Value = serde_json::from_str(&r).map_err(|_| {
                    "IDN_LIBRARY_ARCHIVE_REMOTE: not JSON (the destination's JSON: {\"kind\": \"drive\" | \"smb\" | \"folder\", …})".to_owned()
                })?;
                let remote = idn_rclone::Remote::from_json(&v)
                    .map_err(|e| format!("IDN_LIBRARY_ARCHIVE_REMOTE: {e}"))?;
                ArchiveStore::Remote {
                    bucket: text("IDN_LIBRARY_ARCHIVE_BUCKET")
                        .filter(|b| !b.is_empty())
                        .unwrap_or_else(|| REMOTE_BUCKET.into()),
                    remote,
                }
            }
            other => {
                return Err(format!(
                    "IDN_LIBRARY_ARCHIVE_STORE: s3 or remote, not {other:?}"
                ));
            }
        };
        let mut s = ArchiveSettings {
            store,
            ..Default::default()
        };
        s.prefix = text("IDN_LIBRARY_S3_PREFIX").unwrap_or_default();
        s.library = text("IDN_LIBRARY_S3_NAME").unwrap_or_default();
        if let Some(n) = number("IDN_LIBRARY_S3_TIMEOUT_S")? {
            s.timeout = Duration::from_secs(n);
        }
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_AFTER_DAYS")? {
            s.after_days = u32::try_from(n).unwrap_or(u32::MAX);
        }
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_RECORDINGS_AFTER_DAYS")? {
            s.recordings_after_days = u32::try_from(n).unwrap_or(u32::MAX);
        }
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_MIN_MB")? {
            s.min_bytes = n.saturating_mul(1 << 20);
        }
        s.rate = number("IDN_LIBRARY_ARCHIVE_RATE")?;
        s.restore_on_open = idn_common::switches::on("IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN");
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN_MAX_MB")? {
            s.restore_on_open_max_mb = n;
        }
        s.check()?;
        Ok(Some(s))
    }

    /// The key of the item `id` at library path `path` in a library named `name`:
    /// `PREFIX/LIBRARY/FOLDER/NAME (ID).EXT` (no prefix: `LIBRARY/…`); of a `recording`
    /// (a folder: its name has no ending) `PREFIX/LIBRARY/PATH (ID)`.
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
        let lib = if lib.trim().is_empty() {
            "library".to_owned()
        } else {
            lib.trim().to_owned()
        };
        let prefix = self.prefix.trim().trim_matches('/');
        if prefix.is_empty() {
            format!("{lib}/{path}")
        } else {
            format!("{prefix}/{lib}/{path}")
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

// ---------------------------------------------------------------------------------------
// The bucket.

/// What the archive asks of its bucket: [`idn_s3::Client`]'s calls (another store, or a
/// stand-in in tests, may be given: [`LibraryServer::set_archive_bucket`]). Each blocks;
/// an error that carries no [`idn_s3::Refusal`] is taken as the bucket not answering.
pub trait Bucket: Send + Sync {
    /// The file at `path` put at `key`, sent as `content_type` ("": the store's default);
    /// `progress(sent, size)` returning `false` stops it (`Interrupted`).
    fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()>;
    /// Up to `len` bytes from `start`, and the object's size; `None`: no such object.
    fn get_range(&self, key: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>>;
    /// The object into the file at `path` (by `PATH.part`, carried on from what an earlier
    /// try left); `false`: no such object.
    fn get_to_file(
        &self,
        key: &str,
        path: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool>;
    /// The object's size; `None`: no such object.
    fn head(&self, key: &str) -> io::Result<Option<u64>>;
    /// The object deleted (none there is no error).
    fn delete(&self, key: &str) -> io::Result<()>;
    /// The store brought up when it isn't (a program that serves it started): called on
    /// the archive's thread before its work, so it may take a while. An error: it doesn't
    /// answer yet (waited for, as a bucket that doesn't answer). A store reached directly
    /// has nothing to start.
    fn start(&self) -> io::Result<()> {
        Ok(())
    }
    /// What it started stopped (the library closing, another bucket set): every call
    /// after fails.
    fn halt(&self) {}
    /// How it is doing, for the archive's state (`null`: nothing to say).
    fn state(&self) -> Value {
        Value::Null
    }
}

impl Bucket for idn_s3::Client {
    fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        idn_s3::Client::put_file(self, key, path, content_type, progress)
    }
    fn get_range(&self, key: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        idn_s3::Client::get_range(self, key, start, len)
    }
    fn get_to_file(
        &self,
        key: &str,
        path: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        idn_s3::Client::get_to_file(self, key, path, progress)
    }
    fn head(&self, key: &str) -> io::Result<Option<u64>> {
        idn_s3::Client::head(self, key)
    }
    fn delete(&self, key: &str) -> io::Result<()> {
        idn_s3::Client::delete(self, key)
    }
}

/// A refusal by a store that gives no answer of a server's (a folder the system won't let
/// IDN read or write): taken as a store's refusal is, not tried again as a store that
/// doesn't answer. Carried inside the `io::Error` of a failed call.
#[derive(Debug)]
pub(crate) struct Refused(pub(crate) String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Whether a bucket call's error is the bucket not answering (no answer at all, or a
/// store busy or failing: 5xx; a folder whose share dropped or that isn't there), to be
/// tried again later, rather than a refusal ([`idn_s3::Refusal`] below 500, [`Refused`]).
pub(crate) fn unreachable(e: &io::Error) -> bool {
    if e.get_ref().is_some_and(|inner| inner.is::<Refused>()) {
        return false;
    }
    match idn_s3::refusal(e) {
        Some(r) => r.status >= 500,
        None => !matches!(
            e.kind(),
            io::ErrorKind::Interrupted | io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData
        ),
    }
}

/// A bucket call's error as said: [`BUCKET_UNREACHABLE`] first when the bucket didn't
/// answer.
fn said(e: &io::Error) -> String {
    if unreachable(e) {
        format!("{BUCKET_UNREACHABLE}: {e}")
    } else {
        e.to_string()
    }
}

// ---------------------------------------------------------------------------------------
// Reading archived items.

/// Ranges of archived items read, the oldest first: (key, range number) → the bytes.
type Ranges = VecDeque<((String, u64), Arc<Vec<u8>>)>;

/// The bucket and the ranges of archived items read lately.
pub struct Reader {
    bucket: RwLock<Option<Arc<dyn Bucket>>>,
    /// Ranges read, the oldest first.
    cache: Mutex<Ranges>,
    /// Ranges being read ahead.
    ahead: Mutex<BTreeSet<(String, u64)>>,
    /// How many ranges are kept.
    keep: std::sync::atomic::AtomicUsize,
}

/// A range's size: what one answer of a link carries at most.
const RANGE: u64 = crate::proxy::CHUNK;

impl Reader {
    fn new() -> Reader {
        Reader {
            bucket: RwLock::new(None),
            cache: Mutex::new(VecDeque::new()),
            ahead: Mutex::new(BTreeSet::new()),
            keep: std::sync::atomic::AtomicUsize::new(4),
        }
    }

    pub(crate) fn bucket(&self) -> Option<Arc<dyn Bucket>> {
        self.bucket
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn cached(&self, key: &str, n: u64) -> Option<Arc<Vec<u8>>> {
        let mut c = self.cache.lock_ok();
        let i = c.iter().position(|((k, m), _)| k == key && *m == n)?;
        // (The newest last.)
        let hit = c.remove(i)?;
        let bytes = hit.1.clone();
        c.push_back(hit);
        Some(bytes)
    }

    fn keep_range(&self, key: &str, n: u64, bytes: Arc<Vec<u8>>) {
        let mut c = self.cache.lock_ok();
        c.retain(|((k, m), _)| !(k == key && *m == n));
        c.push_back(((key.to_owned(), n), bytes));
        let keep = self.keep.load(Ordering::Relaxed).max(1);
        while c.len() > keep {
            c.pop_front();
        }
    }

    /// Range `n` of the object at `key` (of `size` bytes), from the cache or the bucket.
    fn range(&self, key: &str, size: u64, n: u64) -> io::Result<Arc<Vec<u8>>> {
        if let Some(b) = self.cached(key, n) {
            return Ok(b);
        }
        let bucket = self
            .bucket()
            .ok_or_else(|| io::Error::other("the library has no bucket set"))?;
        let got = bucket
            .get_range(key, n * RANGE, RANGE)
            .map_err(|e| io::Error::new(e.kind(), said(&e)))?;
        let Some((bytes, total)) = got else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the archived copy isn't in the bucket",
            ));
        };
        if total != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the archived copy in the bucket isn't the item's (another size)",
            ));
        }
        let bytes = Arc::new(bytes);
        self.keep_range(key, n, bytes.clone());
        Ok(bytes)
    }

    /// Up to `len` bytes of the object at `key` (of `size` bytes) from `start`: the rest of
    /// the range `start` is in at most (a reader asks again for more). The next range is
    /// read ahead meanwhile.
    pub(crate) fn read(
        self: &Arc<Self>,
        key: &str,
        size: u64,
        start: u64,
        len: u64,
    ) -> io::Result<Vec<u8>> {
        let n = start / RANGE;
        let bytes = self.range(key, size, n)?;
        let from = usize::try_from(start - n * RANGE).unwrap_or(usize::MAX);
        let to = from.saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
        let out = bytes
            .get(from..to.min(bytes.len()))
            .map(<[u8]>::to_vec)
            .unwrap_or_default();
        // The next range, on a thread of its own (one at a time for each).
        let next = n + 1;
        if next * RANGE < size
            && self.cached(key, next).is_none()
            && self.ahead.lock_ok().insert((key.to_owned(), next))
        {
            let me = self.clone();
            let key = key.to_owned();
            let spawned = std::thread::Builder::new()
                .name("idn-library-ahead".into())
                .spawn({
                    let key = key.clone();
                    let me = me.clone();
                    move || {
                        let _ = me.range(&key, size, next);
                        me.ahead.lock_ok().remove(&(key, next));
                    }
                });
            if spawned.is_err() {
                me.ahead.lock_ok().remove(&(key, next));
            }
        }
        Ok(out)
    }

    fn forget(&self, key: &str) {
        self.cache.lock_ok().retain(|((k, _), _)| k != key);
    }
}

/// An archived item as a play link reads it: from the bucket, through the library.
#[derive(Clone)]
pub struct ArchivedSource {
    reader: Arc<Reader>,
    key: String,
    size: u64,
    /// Its path in the library (its name, its kind).
    path: String,
}

impl fmt::Debug for ArchivedSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchivedSource")
            .field("key", &self.key)
            .field("size", &self.size)
            .finish()
    }
}

impl ArchivedSource {
    /// Its size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Its path in the library.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Up to `len` bytes from `start` (fewer at a range's end: ask again for the rest).
    pub fn read(&self, start: u64, len: u64) -> io::Result<Vec<u8>> {
        self.reader.read(&self.key, self.size, start, len)
    }

    /// The answer to a link's `GET` or `HEAD` (`range`: its `Range` header), as
    /// [`crate::proxy::file_answer`] answers a file's, at most `chunk` bytes: `503` with
    /// [`BUCKET_UNREACHABLE`] while the bucket doesn't answer, `404` when the object is
    /// missing.
    pub fn answer(&self, method: &str, range: Option<&str>, chunk: u64) -> Response {
        let ctype = crate::links::content_type(Path::new(&self.path));
        let src = self.clone();
        let r = crate::proxy::range_answer(
            method,
            range,
            self.size,
            ctype,
            chunk.min(RANGE),
            move |start, len| src.read(start, len),
        );
        match r {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Response::json_err("404 Not Found", &e.to_string())
            }
            Err(e) => Response::json_err("503 Service Unavailable", &e.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------------------
// The library's archive state.

/// One job: an item archived, or brought back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Job {
    pub(crate) id: String,
    pub(crate) restore: bool,
}

/// The jobs and how they went.
#[derive(Default)]
pub(crate) struct Jobs {
    pub(crate) queue: VecDeque<Job>,
    pub(crate) running: Option<Job>,
    /// The job under way: its bytes moved so far, of how many.
    pub(crate) progress: Option<(u64, u64)>,
    /// The job under way stops at its next piece.
    pub(crate) stop_running: Arc<AtomicBool>,
    pub(crate) last_error: Option<String>,
    /// The bucket didn't answer: jobs wait until then, the wait doubling each time.
    pub(crate) wait_until: Option<Instant>,
    pub(crate) backoff: Duration,
    /// Deletes the bucket refused that were left, and the tries of those still tried.
    pub(crate) delete_failed: u64,
    pub(crate) delete_tries: BTreeMap<String, u32>,
    /// Restores that failed lately (not for the bucket not answering), by item: when and
    /// why. An open of such an item says why rather than queueing it again at once.
    pub(crate) restore_failed: BTreeMap<String, (Instant, String)>,
    /// When the rule, the trash's objects and the fetched copies were last looked at.
    pub(crate) rule_at: Option<Instant>,
    pub(crate) tidy_at: Option<Instant>,
}

impl Jobs {
    /// The bucket didn't answer (`why`): jobs wait, a while longer each time it goes on.
    fn wait_for_bucket(&mut self, set: &ArchiveSettings, why: String) {
        self.backoff = if self.backoff.is_zero() {
            set.retry_min
        } else {
            (self.backoff * 2).min(set.retry_max)
        };
        self.wait_until = Some(Instant::now() + self.backoff);
        self.last_error = Some(why);
    }

    /// Whether jobs wait for the bucket now.
    fn waiting(&self) -> bool {
        self.wait_until.is_some_and(|t| t > Instant::now())
    }

    /// Job `job` queued, ahead of the others when `first` (a restore someone waits for):
    /// why not when it can't be.
    fn put(&mut self, job: Job, first: bool, max: usize) -> Result<(), String> {
        if self.running.as_ref() == Some(&job) {
            return Ok(());
        }
        let queued = self.queue.contains(&job);
        if queued && !first {
            return Ok(());
        }
        if !queued && self.queue.len() >= max {
            return Err(format!("the archive's queue is full ({max})"));
        }
        // (The other way queued before, or this one further back: this one instead.)
        self.queue.retain(|q| q.id != job.id);
        if first {
            self.queue.push_front(job);
        } else {
            self.queue.push_back(job);
        }
        Ok(())
    }
}

/// The most recordings whose last read is kept (the oldest let go first).
const READS_KEPT: usize = 4096;

/// Recording `id`'s files read now, in `reads` ([`Archive::reads`]).
pub(crate) fn note_read_in(reads: &Mutex<BTreeMap<String, Instant>>, id: &str) {
    let mut r = reads.lock_ok();
    if r.len() >= READS_KEPT && !r.contains_key(id) {
        // (The one read longest ago let go of.)
        if let Some(old) = r.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone()) {
            r.remove(&old);
        }
    }
    r.insert(id.to_owned(), Instant::now());
}

/// A library's archive: its settings, its bucket and reads, its jobs and their thread,
/// and the listened-to log.
pub(crate) struct Archive {
    pub(crate) set: Mutex<Option<ArchiveSettings>>,
    pub(crate) reader: Arc<Reader>,
    pub(crate) jobs: Mutex<Jobs>,
    pub(crate) worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(crate) listened: crate::listened::Log,
    /// When each recording's files were last read here (fetched, played by a link or in
    /// a browser): a recording read lately is followed, played, or a mix of it being
    /// exported, and is not archived meanwhile. Shared with the browser's playing
    /// ([`crate::play`]), which notes its reads itself.
    pub(crate) reads: Arc<Mutex<BTreeMap<String, Instant>>>,
}

impl Archive {
    pub(crate) fn new() -> Archive {
        Archive {
            set: Mutex::new(None),
            reader: Arc::new(Reader::new()),
            jobs: Mutex::new(Jobs::default()),
            worker: Mutex::new(None),
            listened: crate::listened::Log::default(),
            reads: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// The job under way stopped (the library closing).
    pub(crate) fn stop_job(&self) {
        self.jobs
            .lock_ok()
            .stop_running
            .store(true, Ordering::Relaxed);
    }

    /// The job under way stopped and the store stopped (the library closing): a store
    /// served by a program of its own ends with the library.
    pub(crate) fn halt(&self) {
        self.stop_job();
        if let Some(b) = self.reader.bucket() {
            b.halt();
        }
    }

    /// Recording `id`'s files read now.
    pub(crate) fn note_read(&self, id: &str) {
        note_read_in(&self.reads, id);
    }

    /// How long ago recording `id`'s files were last read here (`None`: not since the
    /// library opened).
    pub(crate) fn read_ago(&self, id: &str) -> Option<Duration> {
        self.reads.lock_ok().get(id).map(Instant::elapsed)
    }
}

/// How a job ended badly: the bucket didn't answer (tried again later), or it can't be
/// done (said and dropped).
#[derive(Debug)]
pub(crate) enum JobError {
    Wait(String),
    Fail(String),
}

impl JobError {
    pub(crate) fn of(e: &io::Error) -> JobError {
        if unreachable(e) {
            JobError::Wait(said(e))
        } else {
            JobError::Fail(said(e))
        }
    }
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JobError::Wait(e) | JobError::Fail(e) => f.write_str(e),
        }
    }
}

/// Sleeps as needed so that `done` bytes since `start` keep within `rate` a second.
pub(crate) fn keep_rate(rate: Option<u64>, done: u64, start: Instant) {
    if let Some(r) = rate.filter(|r| *r > 0) {
        let due = Duration::from_secs_f64(done as f64 / r as f64);
        if let Some(wait) = due.checked_sub(start.elapsed()) {
            std::thread::sleep(wait.min(Duration::from_secs(5)));
        }
    }
}

/// How often a job's progress is told on the feed, at most.
pub(crate) const PROGRESS_EVERY: Duration = Duration::from_secs(2);

/// The bytes archived item `e` has in the bucket: a recording's sound files', else its
/// own.
pub(crate) fn bucket_bytes(e: &Entry) -> u64 {
    match &e.archived {
        Some(a) if !a.files.is_empty() => a.files.iter().map(|f| f.size).sum(),
        _ => e.size,
    }
}

/// What a library knows of the items in use that it can't learn from its index alone,
/// taken before the index is held: items whose new bytes are coming in (an upload
/// replacing them), and recordings with an edit list held open by a machine (its name).
pub(crate) struct Busy {
    pub(crate) arriving: BTreeSet<String>,
    pub(crate) edits: BTreeMap<String, String>,
}

impl LibraryServer {
    /// Gives this library a bucket and its archive rule (`None`: none; archived items
    /// stay archived and can't be read until one is set again). Checked first
    /// ([`ArchiveSettings::check`]); nothing is asked of the bucket here (a job or a read
    /// does; a store reached through rclone is started on the archive's thread). The
    /// archive's work runs on a thread of its own from now on. A bucket set before is let
    /// go of (a store it started stopped).
    pub fn set_archive(self: &Arc<Self>, s: Option<ArchiveSettings>) -> Result<(), String> {
        match s {
            None => {
                *self.archive.set.lock_ok() = None;
                let old = self
                    .archive
                    .reader
                    .bucket
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(old) = old {
                    old.halt();
                }
                Ok(())
            }
            Some(s) => {
                s.check()?;
                let bucket: Arc<dyn Bucket> = match &s.store {
                    ArchiveStore::S3 { .. } => {
                        let set = s.store.s3(s.timeout).unwrap_or_default();
                        Arc::new(
                            idn_s3::Client::new(set)
                                .map_err(|e| s.store.hide(&format!("archive: {e}")))?,
                        )
                    }
                    ArchiveStore::Remote { remote, bucket } => Arc::new(remote::RemoteBucket::new(
                        remote.clone(),
                        bucket.trim(),
                        &self.dir.join(META_DIR).join(ARCHIVE_DIR).join("rclone"),
                        s.timeout,
                    )),
                };
                self.set_archive_bucket(s, bucket)
            }
        }
    }

    /// [`set_archive`](Self::set_archive) with `bucket` in place of the one `s`'s store
    /// names (another store; a stand-in in tests). `s`'s limits are checked; its store is
    /// only said ([`archive_settings`](Self::archive_settings)), not reached.
    pub fn set_archive_bucket(
        self: &Arc<Self>,
        s: ArchiveSettings,
        bucket: Arc<dyn Bucket>,
    ) -> Result<(), String> {
        s.check_limits()?;
        self.archive
            .reader
            .keep
            .store(s.cache_ranges, Ordering::Relaxed);
        let old = self
            .archive
            .reader
            .bucket
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .replace(bucket.clone());
        if let Some(old) = old
            && !Arc::ptr_eq(&old, &bucket)
        {
            old.halt();
        }
        *self.archive.set.lock_ok() = Some(s);
        {
            let mut j = self.archive.jobs.lock_ok();
            j.wait_until = None;
            j.backoff = Duration::ZERO;
            // (The rule's first look a while after: not at every start.)
            j.rule_at.get_or_insert_with(Instant::now);
        }
        let mut w = self.archive.worker.lock_ok();
        if w.is_none() {
            let weak = Arc::downgrade(self);
            let stop = self.work.stop.clone();
            *w = Some(
                std::thread::Builder::new()
                    .name("idn-library-archive".into())
                    .spawn(move || worker(weak, stop))
                    .map_err(|e| e.to_string())?,
            );
        }
        Ok(())
    }

    /// The archive's settings as the library says them (never a sign-in); `None`: no
    /// bucket.
    pub fn archive_settings(&self) -> Option<Value> {
        self.archive
            .set
            .lock_ok()
            .as_ref()
            .map(ArchiveSettings::to_json)
    }

    /// The archive's state: `{"bucket", "store", "store_state", "archived_items",
    /// "archived_bytes", "queued", "running", "waiting_s", "last_error",
    /// "delete_failed"}` (`bucket`: one is set; `store`: `s3` or `remote`; `store_state`:
    /// a [`ArchiveStore::Remote`], `{"running", "why"}`; `running`: `{"id", "what",
    /// "done", "total"}`; `waiting_s`: the bucket didn't answer, jobs wait this long yet).
    pub fn archive_status(&self) -> Value {
        let ix = self.index.lock_ok();
        self.archive_status_of(&ix)
    }

    /// [`archive_status`](Self::archive_status) with the index held.
    pub(crate) fn archive_status_of(&self, ix: &index::Index) -> Value {
        let (n, bytes) = ix
            .items()
            .filter(|e| e.archived.is_some())
            .fold((0u64, 0u64), |(n, b), e| (n + 1, b + bucket_bytes(e)));
        let store = self.archive.set.lock_ok().as_ref().map(|s| s.store.kind());
        let state = self
            .archive
            .reader
            .bucket()
            .map_or(Value::Null, |b| b.state());
        let j = self.archive.jobs.lock_ok();
        let waiting = j
            .wait_until
            .map(|t| t.saturating_duration_since(Instant::now()).as_secs());
        let running = j.running.as_ref().map(|r| {
            let (done, total) = j.progress.unwrap_or((0, 0));
            json!({"id": r.id, "what": if r.restore { "restore" } else { "archive" },
                "done": done, "total": total})
        });
        json!({"bucket": store.is_some(), "store": store, "store_state": state,
            "archived_items": n, "archived_bytes": bytes, "queued": j.queue.len(),
            "running": running, "waiting_s": waiting, "last_error": j.last_error,
            "delete_failed": j.delete_failed})
    }

    /// Item `id`'s file in the library's folder, for what needs the file itself (a desk
    /// playing it, an edit): refused with [`ARCHIVED`] while its bytes are in the bucket.
    pub fn local_path(&self, id: &str) -> Result<PathBuf, String> {
        if self
            .index
            .lock_ok()
            .get(id)
            .is_some_and(|e| e.archived.is_some())
        {
            return Err(archived_refusal());
        }
        self.path_of(id).ok_or_else(|| "no such item".into())
    }

    /// The places of the archived items, as a copy's filter rules (rclone's): an
    /// archived item has no file here, and a restore of the library leaves a copy's
    /// older file for it where it is (a recording: its whole folder).
    pub fn archived_places(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .index
            .lock_ok()
            .items()
            .filter(|e| e.archived.is_some())
            .map(|e| {
                let path: Vec<String> = e
                    .path
                    .split('/')
                    .map(crate::recording::glob_escaped)
                    .collect();
                let all = if e.kind == crate::recording::KIND {
                    "/**"
                } else {
                    ""
                };
                format!("/{}{all}", path.join("/"))
            })
            .collect();
        out.sort();
        out
    }

    /// Whether item `id` is archived.
    pub fn is_archived(&self, id: &str) -> bool {
        self.index
            .lock_ok()
            .get(id)
            .is_some_and(|e| e.archived.is_some())
    }

    /// Archived item `id` as a play link reads it ([`ArchivedSource::answer`]): refused
    /// when it isn't archived, or no bucket is set. (A recording's tracks:
    /// [`archived_track`](Self::archived_track).)
    pub fn archived_source(&self, id: &str) -> Result<ArchivedSource, String> {
        let (key, size, path) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or("no such item")?;
            let a = e.archived.as_ref().ok_or("not archived")?;
            if !a.files.is_empty() {
                return Err("a recording: its tracks are read one at a time".into());
            }
            (a.key.clone(), e.size, e.path.clone())
        };
        self.source(key, size, path)
    }

    /// File `file` (its path in the recording) of archived recording `id`, when it is one
    /// of those in the bucket, as a play link reads it: refused when it isn't (a file
    /// still in the recording's folder is read there), or no bucket is set.
    pub fn archived_track(&self, id: &str, file: &str) -> Result<ArchivedSource, String> {
        let (key, size, path) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or("no such item")?;
            let a = e.archived.as_ref().ok_or("not archived")?;
            let f = a
                .files
                .iter()
                .find(|f| f.file == file)
                .ok_or_else(|| format!("no file {file:?} of the recording in the bucket"))?;
            (format!("{}/{}", a.key, f.file), f.size, f.file.clone())
        };
        self.source(key, size, path)
    }

    fn source(&self, key: String, size: u64, path: String) -> Result<ArchivedSource, String> {
        if self.archive.reader.bucket().is_none() {
            return Err(format!(
                "{BUCKET_UNREACHABLE}: the library has no bucket set"
            ));
        }
        Ok(ArchivedSource {
            reader: self.archive.reader.clone(),
            key,
            size,
            path,
        })
    }

    /// Whether archived recording `id` has file `file` (its path in it) in the bucket.
    pub(crate) fn archived_file(&self, id: &str, file: &str) -> bool {
        self.index
            .lock_ok()
            .get(id)
            .and_then(|e| e.archived.as_ref())
            .is_some_and(|a| a.files.iter().any(|f| f.file == file))
    }

    /// Archived item `id` (with `file`: that file of an archived recording) fetched into
    /// the archive's folder to be served over the file channel (a fetch, resumed from
    /// where it stopped): its file there. Blocks while it comes (a fetch from the bucket
    /// starts slower). Refused when it isn't archived or the bucket doesn't give it
    /// ([`BUCKET_UNREACHABLE`] while it doesn't answer).
    pub(crate) fn staged(&self, id: &str, file: Option<&str>) -> Result<PathBuf, String> {
        let (key, size, sha, name, real_id) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or("no such item")?;
            let a = e.archived.as_ref().ok_or("not archived")?;
            match file {
                Some(file) => {
                    let f = a.files.iter().find(|f| f.file == file).ok_or_else(|| {
                        format!("no file {file:?} of the recording in the bucket")
                    })?;
                    (
                        format!("{}/{}", a.key, f.file),
                        f.size,
                        Some(f.sha256.clone()),
                        f.file.clone(),
                        e.id.clone(),
                    )
                }
                None => {
                    let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
                    (a.key.clone(), e.size, e.sha256.clone(), name, e.id.clone())
                }
            }
        };
        let to = self
            .dir
            .join(META_DIR)
            .join(ARCHIVE_DIR)
            .join("stage")
            .join(&real_id)
            .join(&name);
        let fresh = std::fs::metadata(&to).is_ok_and(|m| m.len() == size);
        if !fresh {
            let bucket =
                self.archive.reader.bucket().ok_or_else(|| {
                    format!("{BUCKET_UNREACHABLE}: the library has no bucket set")
                })?;
            let got = std::fs::create_dir_all(to.parent().unwrap_or(&self.dir))
                .and_then(|()| bucket.get_to_file(&key, &to, &mut |_, _| true));
            match got {
                Ok(true) => {}
                Ok(false) => {
                    idn_open_protocol::log::log(&format!(
                        "library: {real_id}: its archived copy isn't in the bucket"
                    ));
                    return Err(format!(
                        "{ARCHIVED}: its archived copy isn't in the library's bucket"
                    ));
                }
                Err(e) => {
                    let why = said(&e);
                    idn_open_protocol::log::log(&format!(
                        "library: {real_id}: fetching its archived copy: {why}"
                    ));
                    return Err(why);
                }
            }
            // (Checked whole once, as it came: what the channel serves is the item.)
            let ok = std::fs::metadata(&to).is_ok_and(|m| m.len() == size)
                && sha.as_ref().is_none_or(|s| {
                    index::sha256_of(&to, 0).is_ok_and(|h| h.eq_ignore_ascii_case(s))
                });
            if !ok {
                let _ = std::fs::remove_file(&to);
                idn_open_protocol::log::log(&format!(
                    "library: {real_id}: its archived copy isn't the item's (size or SHA-256)"
                ));
                return Err(format!(
                    "{ARCHIVED}: the copy in the library's bucket isn't the item's (size or SHA-256)"
                ));
            }
        }
        // (Its last use: kept for the archive's `stage_keep` after it.)
        if let Ok(f) = std::fs::File::options().write(true).open(&to) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
        Ok(to)
    }

    /// What a read that needs archived item `id`'s bytes here is answered (a fetch over
    /// the file channel; a recording's track fetched, which opens the recording). With
    /// [`ArchiveSettings::restore_on_open`] its restore is queued ahead of the others and
    /// the answer is [`RESTORING`] with how far it is ([`BUCKET_UNREACHABLE`] while the
    /// bucket doesn't answer); refused with [`ARCHIVED`] when it is bigger than
    /// [`ArchiveSettings::restore_on_open_max_mb`] (the application asks the person, then
    /// restores it), when its restore failed lately (why), or with the setting off.
    pub(crate) fn opened_archived(&self, id: &str) -> String {
        let Some(set) = self.archive.set.lock_ok().clone() else {
            return format!("{BUCKET_UNREACHABLE}: the library has no bucket set");
        };
        if !set.restore_on_open {
            return archived_refusal();
        }
        let Some((real, size)) = self
            .index
            .lock_ok()
            .get(id)
            .filter(|e| e.archived.is_some())
            .map(|e| (e.id.clone(), bucket_bytes(e)))
        else {
            return "no such item".into();
        };
        let max = set.restore_on_open_max_mb.saturating_mul(1 << 20);
        if max > 0 && size > max {
            return format!(
                "{ARCHIVED}: {} MB in the library's bucket, more than is brought back by itself ({} MB): restore it first",
                size.div_ceil(1 << 20),
                set.restore_on_open_max_mb
            );
        }
        let mut j = self.archive.jobs.lock_ok();
        j.restore_failed
            .retain(|_, (at, _)| at.elapsed() < set.retry_max);
        if let Some((_, why)) = j.restore_failed.get(&real) {
            return format!("{ARCHIVED}: bringing it back failed: {why}");
        }
        let job = Job {
            id: real.clone(),
            restore: true,
        };
        if let Err(why) = j.put(job.clone(), true, set.queue_max) {
            return format!("{ARCHIVED}: its restore can't be queued now ({why})");
        }
        if j.waiting() {
            let last = j.last_error.clone().unwrap_or_default();
            let why = last
                .strip_prefix(BUCKET_UNREACHABLE)
                .map_or(last.as_str(), |w| w.trim_start_matches(':').trim());
            return format!("{BUCKET_UNREACHABLE}: its restore waits for the bucket ({why})");
        }
        let (done, total) = match (j.running.as_ref() == Some(&job), j.progress) {
            (true, Some(p)) => p,
            _ => (0, size),
        };
        format!(
            "{RESTORING}: {done} of {total} bytes back from the library's bucket (ask again shortly)"
        )
    }

    /// What is in use that the index alone doesn't say ([`Busy`]), taken before the index
    /// is held.
    pub(crate) fn busy(&self) -> Busy {
        Busy {
            arriving: self.replacing(),
            edits: self.edit_holds(),
        }
    }

    /// Why item `e` isn't archived now (`None`: it may be). `rule`: by the rule (a pinned
    /// item, one held in use, one too small or read lately is left too; a recording only
    /// with its own days set).
    fn archive_refusal(
        &self,
        ix: &index::Index,
        e: &Entry,
        busy: &Busy,
        rule: Option<(&ArchiveSettings, u64)>,
    ) -> Option<String> {
        if e.archived.is_some() {
            return Some("archived already".into());
        }
        let rec = e.kind == crate::recording::KIND;
        if e.path.starts_with('@') {
            return Some("in an indexed folder (only the library's own folder is archived)".into());
        }
        if !rec && e.sha256.is_none() {
            return Some("its SHA-256 isn't worked out yet: try again shortly".into());
        }
        if busy.arriving.contains(&e.id) {
            return Some("new bytes are coming in for it".into());
        }
        if rec {
            let Some(dir) = ix.full(&e.path).filter(|d| d.is_dir()) else {
                return Some("its folder isn't in the library's folder now".into());
            };
            let idle = self
                .archive
                .set
                .lock_ok()
                .as_ref()
                .map_or(Duration::from_secs(600), |s| s.recording_idle);
            if let Some(why) = self.recording_in_use(&e.id, &dir, busy, idle) {
                return Some(why);
            }
            if recordings::sound_files(&dir).is_empty() {
                return Some("a recording with no sound files in its folder".into());
            }
        } else if ix.full(&e.path).is_none_or(|p| !p.is_file()) {
            return Some("its file isn't in the library's folder now".into());
        }
        if let Some((s, now)) = rule {
            let days = if rec {
                s.recordings_after_days
            } else {
                s.after_days
            };
            if days == 0 && rec {
                return Some("the rule leaves recordings (recordings_after_days: 0)".into());
            }
            if days == 0 {
                return Some("the rule is off (after_days: 0)".into());
            }
            if e.pinned {
                return Some("pinned".into());
            }
            if !ix.holders(&e.id).is_empty() {
                return Some("held in use".into());
            }
            if e.size < s.min_bytes {
                return Some("smaller than the rule's least".into());
            }
            let last = e.used.max(e.mtime).max(e.added);
            if now.saturating_sub(last) < u64::from(days) * 86_400 {
                return Some("read or changed lately".into());
            }
        }
        None
    }

    /// The items of `id` (one) or `folder` (each item in it, at any depth; "" the whole
    /// library), by id.
    fn ids_of(
        ix: &index::Index,
        id: Option<&str>,
        folder: Option<&str>,
    ) -> Result<Vec<String>, String> {
        match (id, folder) {
            (Some(id), None) => Ok(vec![ix.get(id).ok_or("no such item")?.id.clone()]),
            (None, Some(f)) => {
                let f = f.trim_matches('/');
                Ok(ix
                    .items()
                    .filter(|e| f.is_empty() || e.path.starts_with(&format!("{f}/")))
                    .map(|e| e.id.clone())
                    .collect())
            }
            _ => Err("id or folder (one of them)".into()),
        }
    }

    /// Queues `ids` (archives, or `restore`s): those queued, and those left with why.
    fn enqueue(&self, ids: Vec<(String, Option<String>)>, restore: bool) -> Result<Value, String> {
        let max = self
            .archive
            .set
            .lock_ok()
            .as_ref()
            .map(|s| s.queue_max)
            .ok_or("the library has no bucket set")?;
        let mut j = self.archive.jobs.lock_ok();
        let (mut queued, mut skipped) = (Vec::new(), Vec::new());
        for (id, why) in ids {
            if let Some(why) = why {
                skipped.push(json!({"id": id, "why": why}));
                continue;
            }
            let job = Job {
                id: id.clone(),
                restore,
            };
            match j.put(job, false, max) {
                Ok(()) => {
                    // (Asked for again: an open no longer answers why it failed before.)
                    j.restore_failed.remove(&id);
                    queued.push(id);
                }
                Err(why) => skipped.push(json!({"id": id, "why": why})),
            }
        }
        Ok(json!({"queued": queued, "skipped": skipped}))
    }

    /// Queues item `id`, or every item in `folder` ("" the whole library), to be
    /// archived: `{"queued": [ids], "skipped": [{"id", "why"}]}`. Not an item of an
    /// indexed folder, one archived already, one whose SHA-256 isn't known yet, one whose
    /// new bytes are coming in, or a recording in use (being made or fetched, an edit list
    /// of it open, its files read lately: [`ArchiveSettings::recording_idle`]). A pinned
    /// or protected item is archived when asked (only the rule leaves a pinned one).
    pub fn archive(&self, id: Option<&str>, folder: Option<&str>) -> Result<Value, String> {
        let busy = self.busy();
        let ids = {
            let ix = self.index.lock_ok();
            Self::ids_of(&ix, id, folder)?
                .into_iter()
                .map(|i| {
                    let why = ix
                        .get(&i)
                        .and_then(|e| self.archive_refusal(&ix, e, &busy, None));
                    (i, why)
                })
                .collect::<Vec<_>>()
        };
        // (A folder's items archived already are not listed as skipped.)
        let ids = ids
            .into_iter()
            .filter(|(_, why)| id.is_some() || why.as_deref() != Some("archived already"))
            .collect();
        self.enqueue(ids, false)
    }

    /// Queues archived item `id`, or every archived item in `folder`, to be brought back
    /// into the library's folder: as [`archive`](Self::archive) answers.
    pub fn archive_restore(&self, id: Option<&str>, folder: Option<&str>) -> Result<Value, String> {
        let ids = {
            let ix = self.index.lock_ok();
            Self::ids_of(&ix, id, folder)?
                .into_iter()
                .filter_map(|i| {
                    let archived = ix.get(&i).is_some_and(|e| e.archived.is_some());
                    match (archived, id.is_some()) {
                        (true, _) => Some((i, None)),
                        (false, true) => Some((i, Some("not archived".to_owned()))),
                        (false, false) => None,
                    }
                })
                .collect::<Vec<_>>()
        };
        self.enqueue(ids, true)
    }

    /// The job under way stopped (what it sent or fetched is let go of; it is tried again
    /// only when asked again) and the waiting ones dropped: `{"stopped", "dropped"}`.
    pub fn archive_stop(&self) -> Value {
        let mut j = self.archive.jobs.lock_ok();
        j.stop_running.store(true, Ordering::Relaxed);
        let dropped = j.queue.len();
        j.queue.clear();
        json!({"stopped": j.running.as_ref().map(|r| r.id.clone()), "dropped": dropped})
    }

    /// Item `id` pinned (`on`: never archived by the rule) or not: the item now.
    pub fn pin(&self, id: &str, on: bool) -> Result<Item, String> {
        self.flag(id, |e| {
            if e.pinned == on {
                return false;
            }
            e.pinned = on;
            true
        })
    }

    /// Item `id` protected by `by` (`on`) or not: a protected item can't be deleted,
    /// replaced, merged away or removed by a rule until unprotected (archiving it is still
    /// allowed: a move, not a removal). The item now.
    pub fn protect(&self, id: &str, on: bool, by: &str) -> Result<Item, String> {
        let by = by.to_owned();
        self.flag(id, move |e| {
            if e.protected.is_some() == on {
                return false;
            }
            e.protected = on.then(|| index::Protected {
                by: by.clone(),
                at: idn_common::epoch::secs(),
            });
            true
        })
    }

    /// Item `id`'s entry changed by `change` (`true`: it changed; told on the feed).
    fn flag(&self, id: &str, change: impl FnOnce(&mut Entry) -> bool) -> Result<Item, String> {
        {
            let mut ix = self.index.lock_ok();
            let id = ix.get(id).ok_or("no such item")?.id.clone();
            let changed = ix.items.get_mut(&id).is_some_and(change);
            if changed {
                ix.note("changed", &id);
                self.saved(&ix);
            }
        }
        self.item(id).ok_or_else(|| "no such item".into())
    }

    /// An archive event on the feed (its entry not changed: `touched`).
    fn tell_event(&self, kind: &'static str, id: &str, detail: Value) {
        let mut ix = self.index.lock_ok();
        ix.tell(kind, id, Some(detail));
        self.touched(&ix);
    }

    /// The job under way's progress: kept for the status and an open's answer, and told
    /// on the feed (`kind`) at most every [`PROGRESS_EVERY`] (`told`: when last) and at
    /// its end.
    fn progress(&self, kind: &'static str, id: &str, done: u64, total: u64, told: &mut Instant) {
        self.archive.jobs.lock_ok().progress = Some((done, total));
        if told.elapsed() >= PROGRESS_EVERY || done == total {
            *told = Instant::now();
            self.tell_event(kind, id, json!({"done": done, "total": total}));
        }
    }

    /// Archives item `id` now (on the archive's thread): its file's SHA-256 checked
    /// against the index's, the file sent, the object's size checked, then the entry
    /// marked and the file removed.
    pub(crate) fn archive_one(&self, id: &str, stop: &AtomicBool) -> Result<(), JobError> {
        let fail = |m: &str| JobError::Fail(m.to_owned());
        let set = self
            .archive
            .set
            .lock_ok()
            .clone()
            .ok_or_else(|| fail("no bucket set"))?;
        let bucket = self
            .archive
            .reader
            .bucket()
            .ok_or_else(|| fail("no bucket set"))?;
        let busy = self.busy();
        let name = self.name.lock_ok().clone();
        let (file, want, key) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or_else(|| fail("no such item"))?;
            if let Some(why) = self.archive_refusal(&ix, e, &busy, None) {
                return Err(JobError::Fail(why));
            }
            let file = ix.full(&e.path).ok_or_else(|| fail("no such folder"))?;
            // (Its own key, by its id. One that had this id before, given another in the
            // trash since, may hold that key still: never sent over it.)
            let recording = e.kind == crate::recording::KIND;
            let mut key = set.key_for(&name, &e.path, &e.id, recording);
            let mut n = 2;
            while ix.holds_object(&key, &e.id) {
                key = set.key_for(&name, &e.path, &format!("{}-{n}", e.id), recording);
                n += 1;
            }
            (file, e.clone(), key)
        };
        // A recording: its sound files, each beside the others under its key.
        if want.kind == crate::recording::KIND {
            return self.archive_recording(&want, &file, &key, &set, &bucket, stop);
        }
        // The file as the index has it: its size and time, then its bytes.
        let m = std::fs::metadata(&file).map_err(|e| JobError::Fail(e.to_string()))?;
        if (m.len(), index::mtime_of(&m)) != (want.size, want.mtime) {
            return Err(fail(
                "its file changed since it was looked at: try again shortly",
            ));
        }
        let sha = index::sha256_of_until(&file, crate::server::HASH_RATE, stop)
            .map_err(|e| JobError::Fail(e.to_string()))?;
        if want
            .sha256
            .as_deref()
            .is_none_or(|s| !s.eq_ignore_ascii_case(&sha))
        {
            return Err(fail("its file isn't what the index has (another SHA-256)"));
        }
        // Sent, its progress told now and then.
        let start = Instant::now();
        let mut told = Instant::now();
        let ctype = object_type(&want.path);
        let sent = bucket.put_file(&key, &file, ctype, &mut |done, total| {
            keep_rate(set.rate, done, start);
            self.progress("archive_progress", &want.id, done, total, &mut told);
            !stop.load(Ordering::Relaxed) && !self.work.stop.load(Ordering::Relaxed)
        });
        sent.map_err(|e| JobError::of(&e))?;
        match bucket.head(&key) {
            Ok(Some(n)) if n == want.size => {}
            Ok(_) => {
                let _ = bucket.delete(&key);
                return Err(fail("the bucket holds another size than was sent"));
            }
            Err(e) => return Err(JobError::of(&e)),
        }
        // The entry marked, then the file removed (both under the index: a look at the
        // folder meanwhile keeps the item).
        let mut ix = self.index.lock_ok();
        let same = ix.get(id).is_some_and(|e| {
            (
                e.id.as_str(),
                e.path.as_str(),
                e.size,
                e.mtime,
                e.sha256.as_deref(),
                e.archived.is_none(),
            ) == (
                want.id.as_str(),
                want.path.as_str(),
                want.size,
                want.mtime,
                want.sha256.as_deref(),
                true,
            )
        });
        let still = std::fs::metadata(&file)
            .is_ok_and(|m| (m.len(), index::mtime_of(&m)) == (want.size, want.mtime));
        if !same || !still {
            drop(ix);
            let _ = bucket.delete(&key);
            return Err(fail("it changed while it was sent: not archived"));
        }
        let at = idn_common::epoch::secs();
        if let Some(e) = ix.items.get_mut(&want.id) {
            e.archived = Some(Archived {
                at,
                key: key.clone(),
                ..Default::default()
            });
            e.rev += 1;
        }
        if let Err(e) = std::fs::remove_file(&file) {
            idn_open_protocol::log::log(&format!(
                "library: {}: archived, its file not removed: {e}",
                want.id
            ));
        }
        ix.tell("archived", &want.id, Some(json!({"key": key, "at": at})));
        self.saved(&ix);
        Ok(())
    }

    /// Brings archived item `id` back now (on the archive's thread): fetched beside the
    /// library (carried on from an earlier try), its size and SHA-256 checked, put at its
    /// place with its time, the entry no longer archived, the object deleted.
    pub(crate) fn restore_one(&self, id: &str, stop: &AtomicBool) -> Result<(), JobError> {
        let fail = |m: &str| JobError::Fail(m.to_owned());
        let set = self
            .archive
            .set
            .lock_ok()
            .clone()
            .ok_or_else(|| fail("no bucket set"))?;
        let bucket = self
            .archive
            .reader
            .bucket()
            .ok_or_else(|| fail("no bucket set"))?;
        let (want, key, place) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or_else(|| fail("no such item"))?;
            let key = e
                .archived
                .as_ref()
                .ok_or_else(|| fail("not archived"))?
                .key
                .clone();
            let place = ix.full(&e.path).ok_or_else(|| fail("no such folder"))?;
            (e.clone(), key, place)
        };
        // A recording: its sound files, each back into its folder.
        if want.archived.as_ref().is_some_and(|a| !a.files.is_empty()) {
            return self.restore_recording(&want, &set, &bucket, stop);
        }
        let name = want
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&want.path)
            .to_owned();
        let tmp = self
            .dir
            .join(META_DIR)
            .join(ARCHIVE_DIR)
            .join("restore")
            .join(&want.id)
            .join(&name);
        std::fs::create_dir_all(tmp.parent().unwrap_or(&self.dir))
            .map_err(|e| JobError::Fail(e.to_string()))?;
        let start = Instant::now();
        let mut told = Instant::now();
        let got = bucket.get_to_file(&key, &tmp, &mut |done, total| {
            keep_rate(set.rate, done, start);
            self.progress("restore_progress", &want.id, done, total, &mut told);
            !stop.load(Ordering::Relaxed) && !self.work.stop.load(Ordering::Relaxed)
        });
        match got {
            Ok(true) => {}
            Ok(false) => return Err(fail("its archived copy isn't in the bucket")),
            Err(e) => return Err(JobError::of(&e)),
        }
        let sha =
            index::sha256_of_until(&tmp, 0, stop).map_err(|e| JobError::Fail(e.to_string()))?;
        let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        if size != want.size
            || want
                .sha256
                .as_deref()
                .is_some_and(|s| !s.eq_ignore_ascii_case(&sha))
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(fail(
                "the archived copy isn't the item's (size or SHA-256): left in the bucket",
            ));
        }
        // Its time as it was: the next look at the folder finds the item as it is kept.
        if let Ok(f) = std::fs::File::options().write(true).open(&tmp) {
            let _ = f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(want.mtime));
        }
        let mut ix = self.index.lock_ok();
        let now = ix.get(id).cloned();
        let Some(now) = now.filter(|e| e.archived.as_ref().is_some_and(|a| a.key == key)) else {
            return Err(fail("it changed meanwhile (moved back, deleted)"));
        };
        // (Moved since it was asked for: its place now.)
        let place = ix.full(&now.path).unwrap_or(place);
        if place.exists() {
            return Err(fail(
                "a file is at its place in the folder now: move that away first",
            ));
        }
        if let Some(d) = place.parent()
            && let Err(e) = std::fs::create_dir_all(d)
        {
            return Err(JobError::Fail(e.to_string()));
        }
        crate::merge::move_file(&tmp, &place).map_err(|e| JobError::Fail(e.to_string()))?;
        if let Some(e) = ix.items.get_mut(&now.id) {
            e.archived = None;
            e.rev += 1;
            // (Read now: the rule leaves it for its days again.)
            e.used = idn_common::epoch::secs();
        }
        ix.tell("restored", &now.id, None);
        self.saved(&ix);
        drop(ix);
        let _ = std::fs::remove_dir(tmp.parent().unwrap_or(&self.dir));
        self.archive.reader.forget(&key);
        // The object is no longer needed: deleted (a refusal is counted, as the trash's).
        if let Err(e) = bucket.delete(&key) {
            self.delete_refused(&now.id, &key, &e, set.delete_tries, true);
        }
        Ok(())
    }

    /// A delete of `key` (item `id`'s object) refused or failed: a refusal counted, said
    /// once it is given up on after `tries`; `last`: not tried again in any case. Whether
    /// it is given up on.
    fn delete_refused(&self, id: &str, key: &str, e: &io::Error, tries: u32, last: bool) -> bool {
        let mut j = self.archive.jobs.lock_ok();
        if unreachable(e) && !last {
            j.last_error = Some(said(e));
            return false;
        }
        let n = {
            let n = j.delete_tries.entry(id.to_owned()).or_insert(0);
            *n += 1;
            *n
        };
        if n >= tries || last {
            j.delete_tries.remove(id);
            j.delete_failed += 1;
            j.last_error = Some(format!("{key}: not deleted: {}", said(e)));
            drop(j);
            idn_open_protocol::log::log(&format!(
                "library: the archived copy {key} was not deleted from the bucket ({}); left there",
                said(e)
            ));
            return true;
        }
        false
    }

    /// The archived items in the trash past its days: their objects deleted (a
    /// recording's each), then they leave the trash (a recording's small files too).
    /// Stops at the first the bucket doesn't answer.
    pub(crate) fn delete_due(&self) {
        let Some(bucket) = self.archive.reader.bucket() else {
            return;
        };
        let tries = self
            .archive
            .set
            .lock_ok()
            .as_ref()
            .map_or(3, |s| s.delete_tries);
        let due = self.index.lock_ok().archived_trash_due();
        for (id, a) in due {
            let keys: Vec<String> = if a.files.is_empty() {
                vec![a.key.clone()]
            } else {
                a.files
                    .iter()
                    .map(|f| format!("{}/{}", a.key, f.file))
                    .collect()
            };
            let mut gone = true;
            for key in &keys {
                match bucket.delete(key) {
                    Ok(()) => self.archive.reader.forget(key),
                    Err(e) => {
                        if unreachable(&e) {
                            self.archive.jobs.lock_ok().last_error = Some(said(&e));
                            return;
                        }
                        // (Given up on: left in the bucket, the others still deleted.)
                        if !self.delete_refused(&id, key, &e, tries, false) {
                            gone = false;
                        }
                    }
                }
            }
            if gone {
                let mut ix = self.index.lock_ok();
                let path = ix
                    .trash
                    .get(&id)
                    .filter(|t| t.entry.archived.as_ref().is_some_and(|x| x.key == a.key))
                    .map(|t| t.entry.path.clone());
                if let Some(path) = path {
                    // (A recording's small files went into the trash with it.)
                    let _ = std::fs::remove_dir_all(ix.trashed_at(&path, &id));
                    ix.trash.remove(&id);
                    self.saved(&ix);
                }
            }
        }
    }

    /// The rule's items queued now (none while it is off for both items and recordings):
    /// their ids.
    pub fn archive_rule_now(&self) -> Vec<String> {
        let Some(set) = self.archive.set.lock_ok().clone() else {
            return Vec::new();
        };
        if set.after_days == 0 && set.recordings_after_days == 0 {
            return Vec::new();
        }
        let busy = self.busy();
        let now = idn_common::epoch::secs();
        let ids: Vec<(String, Option<String>)> = {
            let ix = self.index.lock_ok();
            ix.items()
                .filter(|e| {
                    self.archive_refusal(&ix, e, &busy, Some((&set, now)))
                        .is_none()
                })
                .map(|e| (e.id.clone(), None))
                .collect()
        };
        match self.enqueue(ids, false) {
            Ok(v) => v["queued"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| i.as_str().map(str::to_owned))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// The copies fetched to be served over the file channel, unused for `keep`, removed;
    /// and those of items no longer archived.
    fn tidy_stage(&self, keep: Duration) {
        let dir = self.dir.join(META_DIR).join(ARCHIVE_DIR).join("stage");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };
        for d in rd.flatten() {
            let id = d.file_name().to_string_lossy().into_owned();
            let archived = self.is_archived(&id);
            let old = std::fs::read_dir(d.path())
                .into_iter()
                .flatten()
                .flatten()
                .all(|f| {
                    f.metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_none_or(|age| age >= keep)
                });
            if !archived || old {
                let _ = std::fs::remove_dir_all(d.path());
            }
        }
    }
}

/// The archive's thread: the store brought up (a store reached through rclone started
/// here, not as the library opens), one job at a time; the rule, the trash's objects and
/// the fetched copies looked at now and then; a bucket that doesn't answer waited for.
fn worker(lib: Weak<LibraryServer>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        let Some(s) = lib.upgrade() else { return };
        let set = s.archive.set.lock_ok().clone();
        let Some(set) = set else {
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        // The store first: while it doesn't answer, everything waits as for a bucket that
        // doesn't (the wait said in the status).
        let waiting = s.archive.jobs.lock_ok().waiting();
        if !waiting
            && let Some(b) = s.archive.reader.bucket()
            && let Err(e) = b.start()
        {
            s.archive
                .jobs
                .lock_ok()
                .wait_for_bucket(&set, format!("{BUCKET_UNREACHABLE}: {e}"));
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        // The rule and the trash's objects, now and then.
        let (rule_due, tidy_due) = {
            let j = s.archive.jobs.lock_ok();
            let waiting = j.waiting();
            (
                !waiting && j.rule_at.is_none_or(|t| t.elapsed() >= set.rule_every),
                !waiting
                    && j.tidy_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(60)),
            )
        };
        if rule_due {
            s.archive.jobs.lock_ok().rule_at = Some(Instant::now());
            s.archive_rule_now();
        }
        if tidy_due {
            s.archive.jobs.lock_ok().tidy_at = Some(Instant::now());
            s.delete_due();
            s.tidy_stage(set.stage_keep);
            s.archive.listened.prune(&s.dir);
        }
        // The next job, unless the bucket is waited for.
        let next = {
            let mut j = s.archive.jobs.lock_ok();
            if j.waiting() {
                None
            } else {
                let job = j.queue.pop_front();
                if job.is_some() {
                    j.stop_running = Arc::new(AtomicBool::new(false));
                    j.running = job.clone();
                    j.progress = None;
                }
                job.map(|job| (job, j.stop_running.clone()))
            }
        };
        let Some((job, halt)) = next else {
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        let r = if job.restore {
            s.restore_one(&job.id, &halt)
        } else {
            s.archive_one(&job.id, &halt)
        };
        let what = if job.restore { "restore" } else { "archive" };
        let mut j = s.archive.jobs.lock_ok();
        j.running = None;
        j.progress = None;
        match r {
            Ok(()) => {
                j.wait_until = None;
                j.backoff = Duration::ZERO;
                j.restore_failed.remove(&job.id);
                // (The bucket answers and the job went through: nothing is wrong now.)
                j.last_error = None;
            }
            // Stopped: dropped, not tried again unless asked.
            Err(_) if halt.load(Ordering::Relaxed) => {}
            Err(JobError::Wait(e)) => {
                // (Tried again first once the bucket answers.)
                j.queue.push_front(job);
                j.wait_for_bucket(&set, e);
            }
            Err(JobError::Fail(e)) => {
                j.last_error = Some(format!("{}: {e}", job.id));
                if job.restore {
                    j.restore_failed
                        .insert(job.id.clone(), (Instant::now(), e.clone()));
                }
                drop(j);
                s.tell_event("archive_failed", &job.id, json!({"what": what, "error": e}));
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// The requests and a program's calls.

/// The archive's requests, `None` when `kind` isn't one:
/// - `archive` / `archive_restore` `{"id"} | {"folder"}` → `{"queued", "skipped"}`;
/// - `archive_stop` `{}` → `{"stopped", "dropped"}`;
/// - `archive_status` `{}` → the archive's state;
/// - `pin` / `unpin` / `protect` / `unprotect` `{"id"}` → the item;
/// - `listened` `{"id"?, "from"?, "to"?, "after"?, "limit"?}` → `{"entries", "next"}`
///   (administrators only).
///
/// A viewer's token changes nothing; a protection is taken off by an administrator or by
/// whoever put it on.
pub(crate) fn request(
    lib: &LibraryServer,
    who: &Caller,
    kind: &str,
    v: &Value,
) -> Option<Result<Value, String>> {
    const VIEWER: &str = "a read-only token doesn't change the library";
    let id = || v["id"].as_str();
    let item = |r: Result<Item, String>| r.map(|i| i.to_json());
    let changes = who.role != "viewer";
    Some(match kind {
        kinds::ARCHIVE | kinds::ARCHIVE_RESTORE => {
            refuse_unknown_fields(kind, v, &["id", "folder"]).and_then(|()| {
                if !changes {
                    return Err(VIEWER.into());
                }
                if kind == kinds::ARCHIVE {
                    lib.archive(id(), v["folder"].as_str())
                } else {
                    lib.archive_restore(id(), v["folder"].as_str())
                }
            })
        }
        kinds::ARCHIVE_STOP => refuse_unknown_fields(kind, v, &[]).and_then(|()| {
            if !changes {
                return Err(VIEWER.into());
            }
            Ok(lib.archive_stop())
        }),
        kinds::ARCHIVE_STATUS => Ok(lib.archive_status()),
        kinds::PIN | kinds::UNPIN => refuse_unknown_fields(kind, v, &["id"]).and_then(|()| {
            if !changes {
                return Err(VIEWER.into());
            }
            item(lib.pin(id().unwrap_or(""), kind == kinds::PIN))
        }),
        kinds::PROTECT => refuse_unknown_fields(kind, v, &["id"]).and_then(|()| {
            if !changes {
                return Err(VIEWER.into());
            }
            item(lib.protect(id().unwrap_or(""), true, &who.label()))
        }),
        kinds::UNPROTECT => refuse_unknown_fields(kind, v, &["id"]).and_then(|()| {
            let by = lib
                .index
                .lock_ok()
                .get(id().unwrap_or(""))
                .and_then(|e| e.protected.as_ref().map(|p| p.by.clone()));
            if !(who.admin() || (changes && by.as_deref() == Some(who.label().as_str()))) {
                return Err(
                    "only an administrator, or who protected it, unprotects an item".into(),
                );
            }
            item(lib.protect(id().unwrap_or(""), false, &who.label()))
        }),
        kinds::LISTENED => refuse_unknown_fields(kind, v, &["id", "from", "to", "after", "limit"])
            .and_then(|()| {
                if !who.admin() {
                    return Err("only the site's administrators read who listened".into());
                }
                Ok(lib.listened(
                    id(),
                    v["from"].as_u64().unwrap_or(0),
                    v["to"].as_u64().unwrap_or(u64::MAX),
                    v["after"].as_u64().unwrap_or(0),
                    v["limit"].as_u64().unwrap_or(100) as usize,
                ))
            }),
        _ => return None,
    })
}

impl LibraryServer {
    /// A play link made, or a fetch begun, for item `id` by machine `from` (`how`:
    /// `link`, `fetch`): its last use kept ([`note_used`](Self::note_used)) and, with the
    /// listened-to log on ([`set_listened`](Self::set_listened)), written there.
    pub fn note_played(&self, from: &Peer, id: &str, how: &str) {
        self.note_used(id);
        if self.archive.listened.on() {
            let who = self.caller(from, &Value::Null);
            let id = self
                .index
                .lock_ok()
                .get(id)
                .map_or_else(|| id.to_owned(), |e| e.id.clone());
            self.archive.listened.record(&self.dir, &who, &id, how);
        }
    }

    /// The listened-to log on (`on`; off by default) or off, each entry kept `keep_days`
    /// (1 to 3650; default 365).
    pub fn set_listened(&self, on: bool, keep_days: u32) -> Result<(), String> {
        if !(1..=3650).contains(&keep_days) {
            return Err("listened: keep_days, 1 to 3650".into());
        }
        self.archive.listened.set(on, keep_days);
        Ok(())
    }

    /// The listened-to log (of item `id` only, when given) from `from` to `to` (Unix
    /// seconds), after entry `after` (a page's `next`), at most `limit` (1–1000):
    /// `{"on", "entries": [{"seq", "at", "id", "user", "machine", "how"}], "next"}`
    /// (`next`: `null` once there is no more).
    pub fn listened(
        &self,
        id: Option<&str>,
        from: u64,
        to: u64,
        after: u64,
        limit: usize,
    ) -> Value {
        let id = id.map(|i| {
            self.index
                .lock_ok()
                .get(i)
                .map_or_else(|| i.to_owned(), |e| e.id.clone())
        });
        let mut v = self.archive.listened.read(
            &self.dir,
            id.as_deref(),
            from,
            to,
            after,
            limit.clamp(1, 1000),
        );
        v["on"] = json!(self.archive.listened.on());
        v
    }

    /// The file behind a channel file id for machine `from` ([`file`](Self::file)); a
    /// fetch of an item written in the listened-to log. `Ok(None)`: no such file here
    /// (answered so). An archived item's, or an archived recording's track (which opens
    /// the recording), is brought back by itself and refused meanwhile with
    /// [`RESTORING`] and how far it is ([`opened_archived`](Self::opened_archived):
    /// [`ARCHIVED`] when it isn't brought back by itself, [`BUCKET_UNREACHABLE`] while the
    /// bucket doesn't answer); with [`ArchiveSettings::restore_on_open`] off it is fetched
    /// from the bucket first and served from there (a slower start).
    pub fn file_for(&self, from: &Peer, id: &str) -> Result<Option<PathBuf>, String> {
        let Some(rest) = id.strip_prefix(crate::FILE_PREFIX) else {
            return Ok(self.file(id));
        };
        let (item, file) = match rest.split_once('/') {
            Some((i, f)) => (i, Some(f)),
            None => (rest, None),
        };
        // (A recording's small files stay in its folder: served from there as any.)
        let in_bucket = match file {
            Some(f) => self.archived_file(item, f),
            None => self.is_archived(item),
        };
        if in_bucket {
            let open = self
                .archive
                .set
                .lock_ok()
                .as_ref()
                .is_none_or(|s| s.restore_on_open);
            if open {
                return Err(self.opened_archived(item));
            }
            let p = self.staged(item, file)?;
            if file.is_none() {
                self.note_played(from, item, "fetch");
            } else {
                self.archive.note_read(&self.real_id(item));
            }
            return Ok(Some(p));
        }
        if file.is_none() {
            let Some(p) = self.file(id) else {
                return Ok(None);
            };
            if self.archive.listened.on() {
                self.note_played(from, item, "fetch");
            }
            return Ok(Some(p));
        }
        Ok(self.file(id))
    }

    /// Item `id`'s own id (an alias: the item it answers as now).
    pub(crate) fn real_id(&self, id: &str) -> String {
        self.index
            .lock_ok()
            .get(id)
            .map_or_else(|| id.to_owned(), |e| e.id.clone())
    }
}

impl Library {
    /// Archives item `id` (its bytes moved into the library's bucket; it still plays and
    /// fetches from there): `{"queued": [ids], "skipped": [{"id", "why"}]}`.
    pub fn archive(&self, id: &str) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE, json!({ "id": id }).to_string().as_bytes())
    }

    /// Archives every item in `folder` ("" the whole library), as [`archive`](Self::archive).
    pub fn archive_folder(&self, folder: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE,
            json!({ "folder": folder }).to_string().as_bytes(),
        )
    }

    /// Brings archived item `id` back into the library's folder (what an edit, a replace
    /// or a desk playing it needs): as [`archive`](Self::archive) answers. The item says
    /// `archived: false` once it is back (a `restored` event).
    pub fn archive_restore(&self, id: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_RESTORE,
            json!({ "id": id }).to_string().as_bytes(),
        )
    }

    /// Brings every archived item in `folder` back, as [`archive_restore`](Self::archive_restore).
    pub fn archive_restore_folder(&self, folder: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_RESTORE,
            json!({ "folder": folder }).to_string().as_bytes(),
        )
    }

    /// Stops the archive job under way and drops those waiting: `{"stopped", "dropped"}`.
    pub fn archive_stop(&self) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE_STOP, b"{}")
    }

    /// The archive's state: `{"bucket", "store", "store_state", "archived_items",
    /// "archived_bytes", "queued", "running", "waiting_s", "last_error", "delete_failed"}`
    /// ([`LibraryServer::archive_status`]).
    pub fn archive_status(&self) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE_STATUS, b"{}")
    }

    /// Item `id` pinned: never archived by the library's rule. The item now.
    pub fn pin(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::PIN, id)
    }

    /// Item `id` no longer pinned. The item now.
    pub fn unpin(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::UNPIN, id)
    }

    /// Item `id` protected: it can't be deleted, replaced, merged away or removed by a
    /// rule until unprotected (archiving it is still allowed). The item now.
    pub fn protect(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::PROTECT, id)
    }

    /// Item `id` no longer protected (an administrator, or who protected it). The item
    /// now.
    pub fn unprotect(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::UNPROTECT, id)
    }

    fn item_call(&self, kind: &str, id: &str) -> io::Result<Item> {
        let v = self.ask_json(kind, json!({ "id": id }).to_string().as_bytes())?;
        Item::from_json(&v).ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// Who listened: the listened-to log (item `id`'s only, when given) from `from` to
    /// `to` (Unix seconds), after entry `after` (0 the first page; then the answer's
    /// `next`), at most `limit` entries: `{"on", "entries": [{"seq", "at", "id", "user",
    /// "machine", "how"}], "next"}`. Needs an administrator's token.
    pub fn listened(
        &self,
        id: Option<&str>,
        from: u64,
        to: u64,
        after: u64,
        limit: usize,
    ) -> io::Result<Value> {
        let mut v = json!({"from": from, "to": to, "after": after, "limit": limit});
        if let Some(id) = id {
            v["id"] = json!(id);
        }
        self.ask_json(kinds::LISTENED, v.to_string().as_bytes())
    }
}

#[cfg(test)]
mod tests;
