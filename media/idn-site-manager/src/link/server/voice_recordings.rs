//! Where Voice's recorded sound is kept ([`Config::voice_recordings`](super::Config)):
//! with the other state files in the store (the default), in the state folder alone, in
//! an S3-compatible bucket (Garage, MinIO, AWS S3 and the like), or in a Google Drive or
//! on an SMB share, which rclone serves as a bucket on this machine, or in a folder,
//! written directly (no rclone program).

use serde::Deserialize;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// Voice's recordings, under the state folder (`voice/rec`): the folder the store's copy
/// of the state folder leaves out unless they are kept there.
pub const VOICE_REC_FOLDER: &str = "voice/rec";

/// rclone's work files for a destination it serves ([`RecordingsStore::Remote`]: a Drive
/// or a share), under the state folder.
pub const VOICE_REC_WORK: &str = "voice/rec-store";
/// The folder under the state folder the transcripts' models are read from unless one is
/// set ([`VoiceTranscripts::models_dir`]).
pub const MODELS_FOLDER: &str = "models";

/// Where Voice's recordings are kept ([`Config::voice_recordings`](super::Config)).
#[derive(Debug, Clone, Default)]
pub struct VoiceRecordings {
    /// The store they go to; changed later, the clips made before stay where they were
    /// put and are still read from there.
    pub store: RecordingsStore,
    /// How transcripts of them are made on request.
    pub transcripts: VoiceTranscripts,
}

impl VoiceRecordings {
    /// The folders under the state folder `dir` the store's copy of it leaves out: the
    /// store's own ([`RecordingsStore::folders_left_out`]) and the models' folder
    /// ([`VoiceTranscripts::folder_left_out`]).
    pub fn folders_left_out(&self, dir: &std::path::Path) -> Vec<String> {
        let mut out = self.store.folders_left_out();
        out.extend(self.transcripts.folder_left_out(dir));
        out
    }
}

/// How transcripts of Voice's recordings are made on request (§V.7): by whisper on this
/// machine, when the program is built with it; nothing is downloaded for one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VoiceTranscripts {
    /// The folder the models are read from (`ggml-NAME.bin`); `None`: `models` in the
    /// state folder.
    pub models_dir: Option<std::path::PathBuf>,
    /// The program whisper runs in at the lowest priority (one that serves as a captions
    /// worker); `None`: looked for beside this program and where helpers are.
    pub worker: Option<std::path::PathBuf>,
    /// whisper runs in this process, at normal priority, with no worker program.
    pub in_process: bool,
    /// The CPU threads one transcript job uses, in the worker or in this process; 0 (the
    /// default): all but two.
    pub threads: usize,
}

impl VoiceTranscripts {
    /// These settings from the environment: `IDN_VOICE_TRANSCRIPT_MODELS` (the models'
    /// folder), `IDN_VOICE_TRANSCRIPT_WORKER` (the worker program),
    /// `IDN_VOICE_TRANSCRIPT_IN_PROCESS` (`on`: no worker) and
    /// `IDN_VOICE_TRANSCRIPT_THREADS` (a job's CPU threads; not a number: the default).
    pub fn from_env() -> VoiceTranscripts {
        let var = idn_common::switches::value;
        let path = |name: &str| {
            var(name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from)
        };
        VoiceTranscripts {
            models_dir: path("IDN_VOICE_TRANSCRIPT_MODELS"),
            worker: path("IDN_VOICE_TRANSCRIPT_WORKER"),
            in_process: var("IDN_VOICE_TRANSCRIPT_IN_PROCESS")
                .is_some_and(|v| idn_common::text::parse_on_off(&v) == Some(true)),
            threads: var("IDN_VOICE_TRANSCRIPT_THREADS")
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0),
        }
    }

    /// The folder under the state folder the store's copy of it leaves out for the
    /// models: the default one ([`MODELS_FOLDER`]), or the one set when it is inside
    /// `dir`. Models are large files put there by hand, never the store's to keep.
    pub fn folder_left_out(&self, dir: &std::path::Path) -> Option<String> {
        match &self.models_dir {
            None => Some(MODELS_FOLDER.to_owned()),
            Some(set) => {
                let rel = set.strip_prefix(dir).ok()?.to_str()?.replace('\\', "/");
                (!rel.is_empty()).then_some(rel)
            }
        }
    }
}

/// Where Voice's recordings go.
#[derive(Debug, Clone, Default)]
pub enum RecordingsStore {
    /// Files in the state folder, copied into the database with the other state files
    /// (on Postgres; on redb the folder is the store).
    #[default]
    Database,
    /// Files in the state folder only: the database's copy of the folder leaves them
    /// out.
    Folder,
    /// An S3-compatible bucket: each recording is sent there as an Ogg Opus file once
    /// its talk ended, and its file in the state folder removed once the bucket has it.
    S3(S3Settings),
    /// A Google Drive or an SMB share, as rclone serves it on this machine
    /// ([`idn_rclone::ServeS3`]), or a folder (which may be on a mounted share), written
    /// directly with no rclone program ([`idn_rclone::FolderPlace`]): recordings go there
    /// as for [`RecordingsStore::S3`], and lie there as plain Ogg Opus files under their
    /// names.
    Remote(RemoteSettings),
}

/// A destination for Voice's recordings ([`RecordingsStore::Remote`]): a Drive or a share
/// rclone serves, or a folder written directly.
#[derive(Debug, Clone)]
pub struct RemoteSettings {
    /// The destination, with its sign-in: a Drive, an SMB share or a folder.
    pub to: idn_rclone::Remote,
    /// How recordings are sent. Of these only `bucket` (the folder in the destination
    /// the recordings go under; `voice` unless set), `prefix`, `site`, `uploads`,
    /// `retry_min`, `retry_max`, `timeout` and `delete_tries` are used: the address and
    /// the keys are this run's own.
    pub sending: S3Settings,
}

/// The folder in a destination Voice's recordings go under unless set.
pub const REMOTE_BUCKET: &str = "voice";

impl RecordingsStore {
    /// Its name as the settings and the health give it: `database`, `folder`, `s3`,
    /// `remote`.
    pub fn name(&self) -> &'static str {
        match self {
            RecordingsStore::Database => "database",
            RecordingsStore::Folder => "folder",
            RecordingsStore::S3(_) => "s3",
            RecordingsStore::Remote(_) => "remote",
        }
    }

    /// Whether the store's copy of the state folder leaves the recordings' folder
    /// ([`VOICE_REC_FOLDER`]) out.
    pub fn leaves_folder_out(&self) -> bool {
        !matches!(self, RecordingsStore::Database)
    }

    /// The folders under the state folder the store's copy of it leaves out: always
    /// rclone's work files for a served destination ([`VOICE_REC_WORK`]: a cache, made
    /// again when missing), and the recordings' folder unless they are kept there.
    pub fn folders_left_out(&self) -> Vec<String> {
        let mut out = vec![VOICE_REC_WORK.to_owned()];
        if self.leaves_folder_out() {
            out.push(VOICE_REC_FOLDER.to_owned());
        }
        out
    }
}

/// An S3-compatible bucket for Voice's recordings ([`RecordingsStore::S3`]). Its secret
/// is never shown: not in `Debug`, the log, the health or an error.
#[derive(Clone)]
pub struct S3Settings {
    /// The service's address: `https://s3.example.com` (`http://` for one on the site's
    /// own network).
    pub endpoint: String,
    /// The region requests are signed for (`us-east-1` unless set; Garage's is its own
    /// setting, often `garage`).
    pub region: String,
    /// The bucket.
    pub bucket: String,
    /// The keys' first parts (`voice`, `idn/voice`); empty: none.
    pub prefix: String,
    /// The site's part of the keys; `None`: the first 16 hex digits of the site CA's
    /// fingerprint.
    pub site: Option<String>,
    /// The access key's id.
    pub access_key: String,
    /// The access key's secret.
    pub secret_key: String,
    /// Path-style addresses (`https://host/bucket/key`, what Garage and MinIO take; on
    /// unless set) instead of the bucket's own host name (`https://bucket.host/key`).
    pub path_style: bool,
    /// Uploads and removals at once (2, 1 to 16).
    pub uploads: usize,
    /// The first wait after the bucket failed (5 s, 1 to 3600); each next one twice the
    /// last, up to [`retry_max`](Self::retry_max).
    pub retry_min: Duration,
    /// The longest wait between tries (300 s, at least `retry_min`, up to 86400).
    pub retry_max: Duration,
    /// The longest one call to the bucket may take (60 s, 5 to 3600).
    pub timeout: Duration,
    /// Tries of one object's removal (3, 1 to 100): a bucket with versioning or an
    /// object lock may refuse it; after the last try the object is left there for good
    /// (counted in the health's `delete_failed`, logged). The entry goes at once either
    /// way.
    pub delete_tries: u32,
    /// A PEM file of the authority the service's certificate is checked against, beside
    /// the system's (a Garage or MinIO with a certificate of its own); `None`: the
    /// system's alone. Handed to the S3 client as it is; it must exist at the start.
    pub ca: Option<PathBuf>,
}

impl Default for S3Settings {
    fn default() -> S3Settings {
        S3Settings {
            endpoint: String::new(),
            region: DEFAULT_REGION.to_owned(),
            bucket: String::new(),
            prefix: String::new(),
            site: None,
            access_key: String::new(),
            secret_key: String::new(),
            path_style: true,
            uploads: 2,
            retry_min: Duration::from_secs(5),
            retry_max: Duration::from_secs(300),
            timeout: Duration::from_secs(60),
            delete_tries: 3,
            ca: None,
        }
    }
}

/// The region requests are signed for unless set.
pub const DEFAULT_REGION: &str = "us-east-1";

impl std::fmt::Debug for S3Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Settings")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("site", &self.site)
            .field("access_key", &self.access_key)
            .field("secret_key", &"(hidden)")
            .field("path_style", &self.path_style)
            .field("uploads", &self.uploads)
            .field("retry_min", &self.retry_min)
            .field("retry_max", &self.retry_max)
            .field("timeout", &self.timeout)
            .field("delete_tries", &self.delete_tries)
            .field("ca", &self.ca)
            .finish()
    }
}

/// A refusal naming `field` (`voice_recordings.s3.bucket: …`).
fn refused(field: &str, what: &str) -> io::Error {
    idn_common::err::invalid_input(format!("voice_recordings.{field}: {what}"))
}

impl VoiceRecordings {
    /// These settings checked (by [`Config::check`](super::Config::check)): for a bucket,
    /// the address, the bucket and both keys given, the address `https://` or `http://`
    /// with a host, the timings in range. The first refused is named by its field; the
    /// secret is never part of the text.
    pub fn check(&self) -> io::Result<()> {
        let s = match &self.store {
            RecordingsStore::Database | RecordingsStore::Folder => return Ok(()),
            RecordingsStore::Remote(r) => {
                if !matches!(r.to.kind(), "drive" | "smb" | "folder") {
                    return Err(refused(
                        "remote.to",
                        "a Google Drive, an SMB share or a folder (kind drive, smb or folder)",
                    ));
                }
                r.to.check()
                    .map_err(|e| refused("remote.to", &r.to.hide(&e.to_string())))?;
                let bucket = r.sending.bucket.as_str();
                let name_ok = !bucket.is_empty()
                    && bucket.len() <= 63
                    && bucket.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.'
                    });
                if !name_ok {
                    return Err(refused(
                        "remote.bucket",
                        "the folder's name: 1 to 63 lower-case letters, digits, hyphens or dots",
                    ));
                }
                return Self::check_sending("remote", &r.sending);
            }
            RecordingsStore::S3(s) => s,
        };
        let endpoint = s.endpoint.trim();
        if endpoint.is_empty() {
            return Err(refused(
                "s3.endpoint",
                "the bucket service's address is needed",
            ));
        }
        let rest = endpoint
            .strip_prefix("https://")
            .or_else(|| endpoint.strip_prefix("http://"))
            .ok_or_else(|| refused("s3.endpoint", "an https:// or http:// address"))?;
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        if host.is_empty() || host.contains('@') || host.chars().any(char::is_whitespace) {
            return Err(refused(
                "s3.endpoint",
                "an https:// or http:// address with a host (and no user in it)",
            ));
        }
        if s.region.trim().is_empty() {
            return Err(refused("s3.region", "a region is needed"));
        }
        let bucket = s.bucket.trim();
        if bucket.is_empty() {
            return Err(refused("s3.bucket", "the bucket's name is needed"));
        }
        if bucket.contains(['/', '?', '#']) || bucket.chars().any(char::is_whitespace) {
            return Err(refused(
                "s3.bucket",
                "a bucket's name, no slashes or spaces",
            ));
        }
        if s.access_key.trim().is_empty() {
            return Err(refused("s3.access_key", "the access key's id is needed"));
        }
        if s.secret_key.is_empty() {
            return Err(refused(
                "s3.secret_key",
                "the access key's secret is needed",
            ));
        }
        if let Some(ca) = &s.ca
            && !ca.is_file()
        {
            return Err(refused(
                "s3.ca",
                &format!("{}: no such file (the authority's PEM file)", ca.display()),
            ));
        }
        Self::check_sending("s3", s)
    }

    /// The settings every bucket shares, checked; a refusal names `under.FIELD`.
    fn check_sending(under: &str, s: &S3Settings) -> io::Result<()> {
        let refused = |field: &str, what: &str| refused(&format!("{under}.{field}"), what);
        if s.site.as_deref().is_some_and(|v| v.trim().is_empty()) {
            return Err(refused("site", "a name, or left out"));
        }
        if !(1..=16).contains(&s.uploads) {
            return Err(refused(
                "uploads",
                &format!("{}: uploads at once, 1 to 16", s.uploads),
            ));
        }
        let secs = |d: Duration| d.as_secs();
        if !(1..=3600).contains(&secs(s.retry_min)) {
            return Err(refused(
                "retry_min",
                &format!("{}: seconds, 1 to 3600", secs(s.retry_min)),
            ));
        }
        if s.retry_max < s.retry_min || secs(s.retry_max) > 86_400 {
            return Err(refused(
                "retry_max",
                &format!(
                    "{}: seconds, {} to 86400",
                    secs(s.retry_max),
                    secs(s.retry_min)
                ),
            ));
        }
        if !(1..=100).contains(&s.delete_tries) {
            return Err(refused(
                "delete_tries",
                &format!("{}: tries, 1 to 100", s.delete_tries),
            ));
        }
        if !(5..=3600).contains(&secs(s.timeout)) {
            return Err(refused(
                "timeout",
                &format!("{}: seconds, 5 to 3600", secs(s.timeout)),
            ));
        }
        Ok(())
    }

    /// These settings from the environment: `IDN_VOICE_REC_STORE` (`database`, `folder`,
    /// `s3` or `remote`); for `remote`, `IDN_VOICE_REC_REMOTE` (the destination as JSON:
    /// `{"kind": "drive" | "smb" | "folder", …}` with its sign-in), `IDN_VOICE_REC_REMOTE_BUCKET`
    /// (the folder in it, `voice` unless set), `_PREFIX` and `_SITE`; for a bucket, `IDN_VOICE_REC_S3_ENDPOINT`, `_REGION`, `_BUCKET`,
    /// `_PREFIX`, `_SITE`, `_ACCESS_KEY`, `_SECRET_KEY`, `_PATH_STYLE` (`off`:
    /// the bucket's own host name), `_CA` (the authority's PEM file), `_UPLOADS`,
    /// `_RETRY_MIN_S`, `_RETRY_MAX_S`, `_TIMEOUT_S` and `_DELETE_TRIES`. Nothing set: the default (the database). A value that can't be read
    /// is refused naming its variable; what is missing is refused by [`check`](Self::check).
    pub fn from_env() -> io::Result<VoiceRecordings> {
        let var = idn_common::switches::value;
        let transcripts = VoiceTranscripts::from_env();
        let Some(store) = var("IDN_VOICE_REC_STORE") else {
            return Ok(VoiceRecordings {
                transcripts,
                ..Default::default()
            });
        };
        let store = match store.trim().to_ascii_lowercase().as_str() {
            "database" => RecordingsStore::Database,
            "folder" => RecordingsStore::Folder,
            "s3" => {
                let mut s = S3Settings::default();
                let text = |name: &str| var(name).map(|v| v.trim().to_owned());
                if let Some(v) = text("IDN_VOICE_REC_S3_ENDPOINT") {
                    s.endpoint = v;
                }
                if let Some(v) = text("IDN_VOICE_REC_S3_REGION") {
                    s.region = v;
                }
                if let Some(v) = text("IDN_VOICE_REC_S3_BUCKET") {
                    s.bucket = v;
                }
                if let Some(v) = text("IDN_VOICE_REC_S3_PREFIX") {
                    s.prefix = v;
                }
                s.site = text("IDN_VOICE_REC_S3_SITE").filter(|v| !v.is_empty());
                if let Some(v) = text("IDN_VOICE_REC_S3_ACCESS_KEY") {
                    s.access_key = v;
                }
                if let Some(v) = var("IDN_VOICE_REC_S3_SECRET_KEY") {
                    s.secret_key = v.trim().to_owned();
                }
                if var("IDN_VOICE_REC_S3_PATH_STYLE").is_some() {
                    s.path_style = idn_common::switches::on("IDN_VOICE_REC_S3_PATH_STYLE");
                }
                s.ca = text("IDN_VOICE_REC_S3_CA")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from);
                let number =
                    |name: &str, lo: u64, hi: u64, what: &str| -> io::Result<Option<u64>> {
                        var(name)
                            .map(|v| {
                                super::config::env_number::<u64>(
                                    name,
                                    &v,
                                    |n| (lo..=hi).contains(n),
                                    &format!("{what}, {lo} to {hi}"),
                                )
                            })
                            .transpose()
                    };
                if let Some(n) = number("IDN_VOICE_REC_S3_UPLOADS", 1, 16, "uploads at once")? {
                    s.uploads = n as usize;
                }
                if let Some(n) = number("IDN_VOICE_REC_S3_RETRY_MIN_S", 1, 3600, "seconds")? {
                    s.retry_min = Duration::from_secs(n);
                }
                if let Some(n) = number("IDN_VOICE_REC_S3_RETRY_MAX_S", 1, 86_400, "seconds")? {
                    s.retry_max = Duration::from_secs(n);
                }
                if let Some(n) = number("IDN_VOICE_REC_S3_TIMEOUT_S", 5, 3600, "seconds")? {
                    s.timeout = Duration::from_secs(n);
                }
                if let Some(n) = number("IDN_VOICE_REC_S3_DELETE_TRIES", 1, 100, "tries")? {
                    s.delete_tries = n as u32;
                }
                RecordingsStore::S3(s)
            }
            "remote" => {
                let text = |name: &str| var(name).map(|v| v.trim().to_owned());
                let to = var("IDN_VOICE_REC_REMOTE")
                    .ok_or_else(|| {
                        idn_common::err::invalid_input(
                            "IDN_VOICE_REC_REMOTE: needed (the destination as JSON)",
                        )
                    })
                    .and_then(|v| remote_of_text(&v, "IDN_VOICE_REC_REMOTE"))?;
                let mut sending = S3Settings {
                    bucket: REMOTE_BUCKET.to_owned(),
                    ..Default::default()
                };
                if let Some(v) = text("IDN_VOICE_REC_REMOTE_BUCKET") {
                    sending.bucket = v;
                }
                if let Some(v) = text("IDN_VOICE_REC_REMOTE_PREFIX") {
                    sending.prefix = v;
                }
                sending.site = text("IDN_VOICE_REC_REMOTE_SITE").filter(|v| !v.is_empty());
                RecordingsStore::Remote(RemoteSettings { to, sending })
            }
            other => {
                return Err(idn_common::err::invalid_input(format!(
                    "IDN_VOICE_REC_STORE: {other}: database, folder, s3 or remote"
                )));
            }
        };
        Ok(VoiceRecordings { store, transcripts })
    }
}

/// A destination read from the JSON text `text`; a refusal names `what` and never
/// repeats the text (it holds the sign-in).
fn remote_of_text(text: &str, what: &str) -> io::Result<idn_rclone::Remote> {
    let v: serde_json::Value = serde_json::from_str(text)
        .map_err(|_| idn_common::err::invalid_input(format!("{what}: not JSON")))?;
    remote_of(&v, what)
}

/// A destination read from its JSON form; a refusal names `what`.
fn remote_of(v: &serde_json::Value, what: &str) -> io::Result<idn_rclone::Remote> {
    idn_rclone::Remote::from_json(v)
        .map_err(|e| idn_common::err::invalid_input(format!("{what}: {e}")))
}

/// [`VoiceRecordings`] as an application's options or a tenants file give it, as JSON:
/// `{"store": "database" | "folder" | "s3" | "remote", "s3": {…}, "remote": {…}}`, `s3`
/// and `remote` each needed for that store only. Unknown keys are refused; what is missing or out of range is refused by
/// [`VoiceRecordings::check`] at the start.
#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VoiceRecordingsSet {
    /// The store (`database` unless set).
    pub store: Option<StoreName>,
    /// The bucket, for `s3`.
    pub s3: Option<S3Set>,
    /// The destination, for `remote`.
    pub remote: Option<RemoteSet>,
    /// How transcripts are made ([`VoiceTranscripts`]); the keys left out stay as they
    /// were.
    pub transcripts: Option<TranscriptsSet>,
}

/// [`VoiceTranscripts`] as JSON.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TranscriptsSet {
    /// [`VoiceTranscripts::models_dir`].
    #[serde(alias = "modelsDir")]
    pub models_dir: Option<std::path::PathBuf>,
    /// [`VoiceTranscripts::worker`].
    pub worker: Option<std::path::PathBuf>,
    /// [`VoiceTranscripts::in_process`].
    #[serde(alias = "inProcess")]
    pub in_process: Option<bool>,
    /// [`VoiceTranscripts::threads`].
    pub threads: Option<usize>,
}

/// [`RemoteSettings`] as JSON: `to` the destination (`{"kind": "drive" | "smb" |
/// "folder", …}` with its sign-in; a folder may name its `mount`), the rest as for a
/// bucket.
#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RemoteSet {
    /// [`RemoteSettings::to`].
    pub to: Option<serde_json::Value>,
    /// The folder in the destination (`voice` unless set).
    pub bucket: Option<String>,
    /// [`S3Settings::prefix`].
    pub prefix: Option<String>,
    /// [`S3Settings::site`].
    pub site: Option<String>,
    /// [`S3Settings::uploads`].
    pub uploads: Option<usize>,
    /// [`S3Settings::retry_min`], seconds.
    #[serde(alias = "retryMinS")]
    pub retry_min_s: Option<u64>,
    /// [`S3Settings::retry_max`], seconds.
    #[serde(alias = "retryMaxS")]
    pub retry_max_s: Option<u64>,
    /// [`S3Settings::timeout`], seconds.
    #[serde(alias = "timeoutS")]
    pub timeout_s: Option<u64>,
    /// [`S3Settings::delete_tries`].
    #[serde(alias = "deleteTries")]
    pub delete_tries: Option<u32>,
}

impl std::fmt::Debug for RemoteSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSet")
            .field("to", &self.to.as_ref().map(|_| "(a destination)"))
            .field("bucket", &self.bucket)
            .finish_non_exhaustive()
    }
}

impl RemoteSet {
    /// The destination and the sending settings these give, over `before`'s (a
    /// destination left out stays the one before; none before: refused).
    fn settings(&self, before: Option<&RemoteSettings>) -> io::Result<RemoteSettings> {
        let to = match (&self.to, before) {
            (Some(v), _) => remote_of(v, "voice_recordings.remote.to")?,
            (None, Some(b)) => b.to.clone(),
            (None, None) => return Err(refused("remote.to", "the destination is needed")),
        };
        let mut sending = before.map(|b| b.sending.clone()).unwrap_or(S3Settings {
            bucket: REMOTE_BUCKET.to_owned(),
            ..Default::default()
        });
        S3Set {
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
            site: self.site.clone(),
            uploads: self.uploads,
            retry_min_s: self.retry_min_s,
            retry_max_s: self.retry_max_s,
            timeout_s: self.timeout_s,
            delete_tries: self.delete_tries,
            ..Default::default()
        }
        .apply(&mut sending);
        Ok(RemoteSettings { to, sending })
    }
}

/// A store's name in [`VoiceRecordingsSet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreName {
    /// [`RecordingsStore::Database`].
    Database,
    /// [`RecordingsStore::Folder`].
    Folder,
    /// [`RecordingsStore::S3`].
    S3,
    /// [`RecordingsStore::Remote`].
    Remote,
}

/// [`S3Settings`] as JSON. Both spellings of a key are taken: `access_key` and
/// `accessKey` and so on.
#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct S3Set {
    /// [`S3Settings::endpoint`].
    pub endpoint: Option<String>,
    /// [`S3Settings::region`].
    pub region: Option<String>,
    /// [`S3Settings::bucket`].
    pub bucket: Option<String>,
    /// [`S3Settings::prefix`].
    pub prefix: Option<String>,
    /// [`S3Settings::site`].
    pub site: Option<String>,
    /// [`S3Settings::access_key`].
    #[serde(alias = "accessKey")]
    pub access_key: Option<String>,
    /// [`S3Settings::secret_key`].
    #[serde(alias = "secretKey")]
    pub secret_key: Option<String>,
    /// [`S3Settings::path_style`].
    #[serde(alias = "pathStyle")]
    pub path_style: Option<bool>,
    /// [`S3Settings::uploads`].
    pub uploads: Option<usize>,
    /// [`S3Settings::retry_min`], seconds.
    #[serde(alias = "retryMinS")]
    pub retry_min_s: Option<u64>,
    /// [`S3Settings::retry_max`], seconds.
    #[serde(alias = "retryMaxS")]
    pub retry_max_s: Option<u64>,
    /// [`S3Settings::timeout`], seconds.
    #[serde(alias = "timeoutS")]
    pub timeout_s: Option<u64>,
    /// [`S3Settings::delete_tries`].
    #[serde(alias = "deleteTries")]
    pub delete_tries: Option<u32>,
    /// [`S3Settings::ca`]: the authority's PEM file.
    pub ca: Option<PathBuf>,
}

impl std::fmt::Debug for VoiceRecordingsSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceRecordingsSet")
            .field("store", &self.store)
            .field("s3", &self.s3.as_ref().map(|_| "(bucket settings)"))
            .field("remote", &self.remote)
            .finish()
    }
}

impl std::fmt::Debug for S3Set {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Set")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("secret_key", &self.secret_key.as_ref().map(|_| "(hidden)"))
            .finish_non_exhaustive()
    }
}

impl VoiceRecordingsSet {
    /// The settings given set in `to`. A store named takes the place of the one before;
    /// `s3` given with no store named, or with `s3` named, sets the bucket over the one
    /// before (the keys left out as they were). `s3` given for another store is refused.
    pub fn apply(&self, to: &mut VoiceRecordings) -> io::Result<()> {
        if let Some(t) = &self.transcripts {
            if let Some(v) = &t.models_dir {
                to.transcripts.models_dir = Some(v.clone());
            }
            if let Some(v) = &t.worker {
                to.transcripts.worker = Some(v.clone());
            }
            if let Some(v) = t.in_process {
                to.transcripts.in_process = v;
            }
            if let Some(v) = t.threads {
                to.transcripts.threads = v;
            }
        }
        match (self.store, &self.remote) {
            (Some(StoreName::Remote), set) => {
                if self.s3.is_some() {
                    return Err(refused("s3", "given for a store that isn't s3"));
                }
                let before = match &to.store {
                    RecordingsStore::Remote(r) => Some(r.clone()),
                    _ => None,
                };
                let set = set.clone().unwrap_or_default();
                to.store = RecordingsStore::Remote(set.settings(before.as_ref())?);
                return Ok(());
            }
            (Some(_), Some(_)) => {
                return Err(refused("remote", "given for a store that isn't remote"));
            }
            (None, Some(set)) => {
                let RecordingsStore::Remote(before) = &to.store else {
                    return Err(refused("store", "remote given: name the store \"remote\""));
                };
                let now = set.settings(Some(before))?;
                to.store = RecordingsStore::Remote(now);
                return Ok(());
            }
            (_, None) => {}
        }
        match (self.store, &self.s3) {
            // (Taken above.)
            (Some(StoreName::Remote), _) => {}
            (Some(StoreName::Database), None) => to.store = RecordingsStore::Database,
            (Some(StoreName::Folder), None) => to.store = RecordingsStore::Folder,
            (Some(StoreName::Database | StoreName::Folder), Some(_)) => {
                return Err(refused("s3", "given for a store that isn't s3"));
            }
            (Some(StoreName::S3), set) => {
                let mut s = match &to.store {
                    RecordingsStore::S3(s) => s.clone(),
                    _ => S3Settings::default(),
                };
                if let Some(set) = set {
                    set.apply(&mut s);
                }
                to.store = RecordingsStore::S3(s);
            }
            (None, Some(set)) => match &mut to.store {
                RecordingsStore::S3(s) => set.apply(s),
                _ => return Err(refused("store", "s3 given: name the store \"s3\"")),
            },
            (None, None) => {}
        }
        Ok(())
    }
}

impl S3Set {
    /// The keys given set in `to`.
    pub fn apply(&self, to: &mut S3Settings) {
        let text = |v: &Option<String>| v.as_ref().map(|t| t.trim().to_owned());
        if let Some(v) = text(&self.endpoint) {
            to.endpoint = v;
        }
        if let Some(v) = text(&self.region) {
            to.region = v;
        }
        if let Some(v) = text(&self.bucket) {
            to.bucket = v;
        }
        if let Some(v) = text(&self.prefix) {
            to.prefix = v;
        }
        if let Some(v) = text(&self.site) {
            to.site = Some(v);
        }
        if let Some(v) = text(&self.access_key) {
            to.access_key = v;
        }
        if let Some(v) = text(&self.secret_key) {
            to.secret_key = v;
        }
        if let Some(v) = self.path_style {
            to.path_style = v;
        }
        if let Some(v) = self.uploads {
            to.uploads = v;
        }
        if let Some(v) = self.retry_min_s {
            to.retry_min = Duration::from_secs(v);
        }
        if let Some(v) = self.retry_max_s {
            to.retry_max = Duration::from_secs(v);
        }
        if let Some(v) = self.timeout_s {
            to.timeout = Duration::from_secs(v);
        }
        if let Some(v) = self.delete_tries {
            to.delete_tries = v;
        }
        if let Some(v) = &self.ca {
            to.ca = Some(v.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket() -> S3Settings {
        S3Settings {
            endpoint: "https://s3.example.com".into(),
            bucket: "recordings".into(),
            access_key: "AKID".into(),
            secret_key: "very-secret-text".into(),
            ..Default::default()
        }
    }

    fn with(s: S3Settings) -> VoiceRecordings {
        VoiceRecordings {
            store: RecordingsStore::S3(s),
            ..Default::default()
        }
    }

    /// The text of the refusal, which must name `field` first.
    fn refused_by(v: VoiceRecordings, field: &str) -> String {
        let e = v.check().expect_err(field).to_string();
        assert!(
            e.starts_with(&format!("voice_recordings.{field}: ")),
            "{field}: {e}"
        );
        assert!(!e.contains("very-secret-text"), "{e}");
        e
    }

    /// The database and the folder need nothing; a bucket with everything passes.
    #[test]
    fn whole_settings_pass_the_check() {
        VoiceRecordings::default().check().unwrap();
        VoiceRecordings {
            store: RecordingsStore::Folder,
            ..Default::default()
        }
        .check()
        .unwrap();
        with(bucket()).check().unwrap();
        with(S3Settings {
            endpoint: "http://10.0.0.5:3900".into(),
            region: "garage".into(),
            ..bucket()
        })
        .check()
        .unwrap();
    }

    /// What a bucket needs, missing or wrong, is refused by its field.
    #[test]
    fn a_bucket_missing_a_setting_is_refused_by_its_field() {
        refused_by(
            with(S3Settings {
                endpoint: String::new(),
                ..bucket()
            }),
            "s3.endpoint",
        );
        refused_by(
            with(S3Settings {
                endpoint: "s3.example.com".into(),
                ..bucket()
            }),
            "s3.endpoint",
        );
        refused_by(
            with(S3Settings {
                endpoint: "ftp://s3.example.com".into(),
                ..bucket()
            }),
            "s3.endpoint",
        );
        refused_by(
            with(S3Settings {
                endpoint: "https://".into(),
                ..bucket()
            }),
            "s3.endpoint",
        );
        refused_by(
            with(S3Settings {
                bucket: " ".into(),
                ..bucket()
            }),
            "s3.bucket",
        );
        refused_by(
            with(S3Settings {
                access_key: String::new(),
                ..bucket()
            }),
            "s3.access_key",
        );
        refused_by(
            with(S3Settings {
                secret_key: String::new(),
                ..bucket()
            }),
            "s3.secret_key",
        );
        refused_by(
            with(S3Settings {
                uploads: 0,
                ..bucket()
            }),
            "s3.uploads",
        );
        refused_by(
            with(S3Settings {
                retry_max: Duration::from_secs(1),
                ..bucket()
            }),
            "s3.retry_max",
        );
        refused_by(
            with(S3Settings {
                delete_tries: 0,
                ..bucket()
            }),
            "s3.delete_tries",
        );
        let e = refused_by(
            with(S3Settings {
                ca: Some(PathBuf::from("/nowhere/garage-ca.pem")),
                ..bucket()
            }),
            "s3.ca",
        );
        assert!(e.contains("/nowhere/garage-ca.pem"), "{e}");
    }

    /// An authority file that is there passes, and is carried as it was given.
    #[test]
    fn the_authority_file_is_carried() {
        let d = idn_common::testing::TempDir::new("sm-voice-rec-ca");
        std::fs::create_dir_all(d.path()).unwrap();
        let pem = d.join("ca.pem");
        std::fs::write(&pem, b"-----BEGIN CERTIFICATE-----\n").unwrap();
        let set: VoiceRecordingsSet = serde_json::from_value(serde_json::json!({
            "store": "s3",
            "s3": {
                "endpoint": "https://garage.example.net:3900",
                "bucket": "recordings",
                "accessKey": "AKID",
                "secretKey": "very-secret-text",
                "ca": pem,
                "deleteTries": 5
            }
        }))
        .unwrap();
        let mut v = VoiceRecordings::default();
        set.apply(&mut v).unwrap();
        v.check().unwrap();
        let RecordingsStore::S3(s) = &v.store else {
            panic!("not s3");
        };
        assert_eq!(s.ca.as_deref(), Some(pem.as_path()));
        assert_eq!(s.delete_tries, 5);
    }

    /// The secret is never shown by `Debug`.
    #[test]
    fn the_secret_is_never_shown() {
        let text = format!("{:?}", with(bucket()));
        assert!(!text.contains("very-secret-text"), "{text}");
        assert!(text.contains("AKID"), "{text}");
        let set: VoiceRecordingsSet = serde_json::from_value(serde_json::json!({
            "store": "s3",
            "s3": {"secretKey": "very-secret-text"}
        }))
        .unwrap();
        let text = format!("{set:?}");
        assert!(!text.contains("very-secret-text"), "{text}");
    }

    /// The JSON form: both spellings, the defaults kept for what is left out, an unknown
    /// store or key refused as read.
    #[test]
    fn the_models_folder_is_left_out_of_the_stores_copy() {
        let dir = std::path::Path::new("/state");
        let mut v = VoiceRecordings::default();
        assert!(v.folders_left_out(dir).contains(&"models".to_owned()));
        // One set inside the state folder is left out by its own name; one outside it
        // was never in the copy.
        v.transcripts.models_dir = Some(dir.join("speech").join("m"));
        let out = v.folders_left_out(dir);
        assert!(out.contains(&"speech/m".to_owned()), "{out:?}");
        assert!(!out.contains(&"models".to_owned()), "{out:?}");
        v.transcripts.models_dir = Some("/elsewhere/models".into());
        assert_eq!(v.folders_left_out(dir), v.store.folders_left_out());
        v.transcripts.models_dir = Some(dir.to_owned());
        assert_eq!(v.folders_left_out(dir), v.store.folders_left_out());
    }

    #[test]
    fn a_jobs_threads_are_set_and_kept() {
        let mut v = VoiceRecordings::default();
        assert_eq!(v.transcripts.threads, 0);
        let set: VoiceRecordingsSet =
            serde_json::from_str(r#"{"transcripts": {"threads": 4}}"#).unwrap();
        set.apply(&mut v).unwrap();
        assert_eq!(v.transcripts.threads, 4);
        let set: VoiceRecordingsSet =
            serde_json::from_str(r#"{"transcripts": {"inProcess": true}}"#).unwrap();
        set.apply(&mut v).unwrap();
        assert_eq!((v.transcripts.threads, v.transcripts.in_process), (4, true));
    }

    #[test]
    fn the_json_form_sets_the_store() {
        let set: VoiceRecordingsSet = serde_json::from_value(serde_json::json!({
            "store": "s3",
            "s3": {
                "endpoint": "https://s3.example.com",
                "bucket": "recordings",
                "accessKey": "AKID",
                "secret_key": "very-secret-text",
                "pathStyle": false
            }
        }))
        .unwrap();
        let mut v = VoiceRecordings::default();
        set.apply(&mut v).unwrap();
        let RecordingsStore::S3(s) = &v.store else {
            panic!("not s3: {v:?}");
        };
        assert_eq!(s.access_key, "AKID");
        assert_eq!(s.secret_key, "very-secret-text");
        assert!(!s.path_style);
        assert_eq!(s.region, DEFAULT_REGION);
        v.check().unwrap();
        let set: VoiceRecordingsSet =
            serde_json::from_value(serde_json::json!({"store": "folder"})).unwrap();
        set.apply(&mut v).unwrap();
        assert_eq!(v.store.name(), "folder");
        assert!(v.store.leaves_folder_out());
        assert!(!RecordingsStore::Database.leaves_folder_out());
        assert!(
            serde_json::from_value::<VoiceRecordingsSet>(serde_json::json!({"store": "tape"}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<VoiceRecordingsSet>(
                serde_json::json!({"store": "s3", "s3": {"bucketName": "x"}})
            )
            .is_err()
        );
        // A bucket given for another store is refused, not ignored.
        let set: VoiceRecordingsSet =
            serde_json::from_value(serde_json::json!({"store": "folder", "s3": {"bucket": "x"}}))
                .unwrap();
        assert!(set.apply(&mut VoiceRecordings::default()).is_err());
    }

    #[test]
    fn a_remote_store_is_set_checked_and_never_shows_its_sign_in() {
        let set: VoiceRecordingsSet = serde_json::from_value(serde_json::json!({
            "store": "remote",
            "remote": {
                "to": {"kind": "smb", "host": "nas.local", "user": "idn",
                    "pass": "very-secret-text", "share": "media"},
                "prefix": "idn",
                "retryMinS": 9
            }
        }))
        .unwrap();
        let mut v = VoiceRecordings::default();
        set.apply(&mut v).unwrap();
        v.check().unwrap();
        assert_eq!(v.store.name(), "remote");
        assert!(v.store.leaves_folder_out());
        let RecordingsStore::Remote(r) = &v.store else {
            panic!("not remote: {v:?}");
        };
        assert_eq!(r.sending.bucket, REMOTE_BUCKET);
        assert_eq!(r.sending.prefix, "idn");
        assert_eq!(r.sending.retry_min, Duration::from_secs(9));
        assert!(!format!("{v:?} {set:?}").contains("very-secret-text"));
        // Set again without the destination: it stays, the rest changes.
        let again: VoiceRecordingsSet =
            serde_json::from_value(serde_json::json!({"remote": {"bucket": "clips"}})).unwrap();
        again.apply(&mut v).unwrap();
        let RecordingsStore::Remote(r) = &v.store else {
            panic!("not remote: {v:?}");
        };
        assert_eq!((r.to.kind(), r.sending.bucket.as_str()), ("smb", "clips"));
        assert_eq!(r.sending.prefix, "idn");

        let refuse = |j: serde_json::Value, field: &str| {
            let set: VoiceRecordingsSet = serde_json::from_value(j).unwrap();
            let mut v = VoiceRecordings::default();
            let e = set
                .apply(&mut v)
                .and_then(|()| v.check())
                .expect_err(field)
                .to_string();
            assert!(
                e.starts_with(&format!("voice_recordings.{field}")),
                "{field}: {e}"
            );
            assert!(!e.contains("very-secret-text"), "{e}");
        };
        refuse(serde_json::json!({"store": "remote"}), "remote.to");
        refuse(
            serde_json::json!({"store": "remote", "remote": {"to": {"kind": "s3",
                "access_key": "AKID", "secret_key": "very-secret-text", "bucket": "b"}}}),
            "remote.to",
        );
        refuse(
            serde_json::json!({"store": "remote", "remote": {"to": {"kind": "smb",
                "host": "nas", "share": "media", "pass": "very-secret-text"}}}),
            "remote.to",
        );
        refuse(
            serde_json::json!({"store": "remote", "remote": {"to": {"kind": "folder",
                "path": "/srv/voice"}, "bucket": "My Clips"}}),
            "remote.bucket",
        );
        refuse(
            serde_json::json!({"store": "remote", "remote": {"to": {"kind": "folder",
                "path": "/srv/voice"}, "uploads": 99}}),
            "remote.uploads",
        );
        refuse(
            serde_json::json!({"store": "s3", "remote": {"to": {"kind": "folder",
                "path": "/srv/voice"}}}),
            "remote",
        );
        refuse(
            serde_json::json!({"remote": {"to": {"kind": "folder", "path": "/srv/voice"}}}),
            "store",
        );
    }
}
