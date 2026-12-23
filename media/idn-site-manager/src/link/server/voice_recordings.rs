//! Where Voice's recorded sound is kept ([`Config::voice_recordings`](super::Config)):
//! with the other state files in the store (the default), or in a storage location
//! ([`idn_storage`]): a folder, an S3-compatible store, a share, a Google Drive or anything
//! else a location can be. Only the location's id and a folder in it are set here; its
//! address and sign-in are the location's.

use serde::Deserialize;
use std::io;
use std::time::Duration;

/// Voice's recordings, under the state folder (`voice/rec`): the folder the store's copy
/// of the state folder leaves out unless they are kept there.
pub const VOICE_REC_FOLDER: &str = "voice/rec";

/// Recordings on their way to a location ([`RecordingsStore::Location`]), under the state
/// folder: each a file there only while it is sent.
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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RecordingsStore {
    /// Files in the state folder, copied into the database with the other state files
    /// (on Postgres; on redb the folder is the store).
    #[default]
    Database,
    /// A storage location: each recording is sent there as an Ogg Opus file once its talk
    /// ended, and its file in the state folder removed once the location has it. While the
    /// location can't be reached, or isn't set up, they wait and are tried again.
    Location(RecordingsLocation),
}

/// The storage location Voice's recordings go to ([`RecordingsStore::Location`]), and how
/// they are sent. Its speed limit is the location's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingsLocation {
    /// The location's id.
    pub location: String,
    /// The folder in it ([`RECORDINGS_FOLDER`] unless set; empty: its top).
    pub folder: String,
    /// The site's part of the files' names; `None`: the first 16 hex digits of the site CA's
    /// fingerprint.
    pub site: Option<String>,
    /// Recordings sent and removed at once (2, 1 to 16).
    pub uploads: usize,
    /// The first wait after a failure (5 s, 1 to 3600); each next one twice the last, up to
    /// [`retry_max`](Self::retry_max).
    pub retry_min: Duration,
    /// The longest wait between tries (300 s, at least `retry_min`, up to 86400).
    pub retry_max: Duration,
    /// The longest one recording's sending, reading or removal may take (120 s, 5 to 3600).
    pub timeout: Duration,
    /// Tries of one recording's removal (3, 1 to 100): a store with versioning or an object
    /// lock may refuse it; after the last try the file is left there for good (counted in
    /// the health's `delete_failed`, logged). The entry goes at once either way.
    pub delete_tries: u32,
}

/// The folder in a location Voice's recordings go under unless set.
pub const RECORDINGS_FOLDER: &str = "voice";

impl Default for RecordingsLocation {
    fn default() -> RecordingsLocation {
        RecordingsLocation {
            location: String::new(),
            folder: RECORDINGS_FOLDER.to_owned(),
            site: None,
            uploads: 2,
            retry_min: Duration::from_secs(5),
            retry_max: Duration::from_secs(300),
            timeout: Duration::from_secs(120),
            delete_tries: 3,
        }
    }
}

impl RecordingsStore {
    /// Its name as the settings and the health give it: `database` or `location`.
    pub fn name(&self) -> &'static str {
        match self {
            RecordingsStore::Database => "database",
            RecordingsStore::Location(_) => "location",
        }
    }

    /// The id of the storage location they go to; `None`: the database.
    pub fn location(&self) -> Option<&str> {
        match self {
            RecordingsStore::Database => None,
            RecordingsStore::Location(l) => Some(&l.location),
        }
    }

    /// Whether the store's copy of the state folder leaves the recordings' folder
    /// ([`VOICE_REC_FOLDER`]) out.
    pub fn leaves_folder_out(&self) -> bool {
        !matches!(self, RecordingsStore::Database)
    }

    /// The folders under the state folder the store's copy of it leaves out: always
    /// what is on its way to a location ([`VOICE_REC_WORK`]: made again when missing), and
    /// the recordings' folder unless they are kept there.
    pub fn folders_left_out(&self) -> Vec<String> {
        let mut out = vec![VOICE_REC_WORK.to_owned()];
        if self.leaves_folder_out() {
            out.push(VOICE_REC_FOLDER.to_owned());
        }
        out
    }
}

/// A refusal naming `field` (`voice_recordings.location: …`).
fn refused(field: &str, what: &str) -> io::Error {
    idn_common::err::invalid_input(format!("voice_recordings.{field}: {what}"))
}

impl VoiceRecordings {
    /// These settings checked (by [`Config::check`](super::Config::check)): a location named,
    /// its folder a plain path, the numbers in range. The first refused is named by its
    /// field. That the site has the location isn't asked: it may be added later (recordings
    /// wait for it).
    pub fn check(&self) -> io::Result<()> {
        let RecordingsStore::Location(l) = &self.store else {
            return Ok(());
        };
        if l.location.is_empty() {
            return Err(refused("location", "a storage location's id is needed"));
        }
        if !l.folder.is_empty() && !idn_rclone::path::is_path(&l.folder) {
            return Err(refused("folder", "a folder in the location (idn/voice)"));
        }
        if l.site.as_deref().is_some_and(|v| v.trim().is_empty()) {
            return Err(refused("site", "a name, or left out"));
        }
        let within = |field: &str, n: u64, lo: u64, hi: u64, what: &str| {
            if (lo..=hi).contains(&n) {
                Ok(())
            } else {
                Err(refused(field, &format!("{n}: {what}, {lo} to {hi}")))
            }
        };
        let first = l.retry_min.as_secs();
        within("uploads", l.uploads as u64, 1, 16, "recordings at once")?;
        within("retry_min_s", first, 1, 3600, "seconds")?;
        within(
            "retry_max_s",
            l.retry_max.as_secs(),
            first,
            86_400,
            "seconds",
        )?;
        within("timeout_s", l.timeout.as_secs(), 5, 3600, "seconds")?;
        within("delete_tries", l.delete_tries.into(), 1, 100, "tries")
    }

    /// These settings from the environment: `IDN_VOICE_REC_STORE` (`database` or `location`);
    /// for `location`, `IDN_VOICE_REC_LOCATION` (the storage location's id),
    /// `IDN_VOICE_REC_FOLDER` (the folder in it, `voice` unless set; `/`: its top),
    /// `IDN_VOICE_REC_SITE`, `_UPLOADS`, `_RETRY_MIN_S`, `_RETRY_MAX_S`, `_TIMEOUT_S` and
    /// `_DELETE_TRIES`. Nothing set: the default (the database). A value that can't be read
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
            "location" => {
                let mut l = RecordingsLocation::default();
                let number = |name: &str, lo: u64, hi: u64, what: &str| {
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
                let given = VoiceRecordingsSet {
                    location: var("IDN_VOICE_REC_LOCATION"),
                    folder: var("IDN_VOICE_REC_FOLDER"),
                    site: var("IDN_VOICE_REC_SITE").filter(|v| !v.trim().is_empty()),
                    uploads: number("IDN_VOICE_REC_UPLOADS", 1, 16, "recordings at once")?
                        .map(|n| n as usize),
                    retry_min_s: number("IDN_VOICE_REC_RETRY_MIN_S", 1, 3600, "seconds")?,
                    retry_max_s: number("IDN_VOICE_REC_RETRY_MAX_S", 1, 86_400, "seconds")?,
                    timeout_s: number("IDN_VOICE_REC_TIMEOUT_S", 5, 3600, "seconds")?,
                    delete_tries: number("IDN_VOICE_REC_DELETE_TRIES", 1, 100, "tries")?
                        .map(|n| n as u32),
                    ..Default::default()
                };
                given.set_in(&mut l);
                RecordingsStore::Location(l)
            }
            other => {
                return Err(idn_common::err::invalid_input(format!(
                    "IDN_VOICE_REC_STORE: {other}: database or location"
                )));
            }
        };
        Ok(VoiceRecordings { store, transcripts })
    }
}

/// [`VoiceRecordings`] as an application's options or a tenants file give it, as JSON:
/// `{"store": "database"}` or `{"store": "location", "location": ID, "folder"?, …}`. Both
/// spellings of a key are taken (`retry_min_s`, `retryMinS`). Unknown keys are refused; what
/// is missing or out of range is refused by [`VoiceRecordings::check`] at the start.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VoiceRecordingsSet {
    /// The store (`database` unless set).
    pub store: Option<StoreName>,
    /// [`RecordingsLocation::location`].
    pub location: Option<String>,
    /// [`RecordingsLocation::folder`].
    pub folder: Option<String>,
    /// [`RecordingsLocation::site`].
    pub site: Option<String>,
    /// [`RecordingsLocation::uploads`].
    pub uploads: Option<usize>,
    /// [`RecordingsLocation::retry_min`], seconds.
    #[serde(alias = "retryMinS")]
    pub retry_min_s: Option<u64>,
    /// [`RecordingsLocation::retry_max`], seconds.
    #[serde(alias = "retryMaxS")]
    pub retry_max_s: Option<u64>,
    /// [`RecordingsLocation::timeout`], seconds.
    #[serde(alias = "timeoutS")]
    pub timeout_s: Option<u64>,
    /// [`RecordingsLocation::delete_tries`].
    #[serde(alias = "deleteTries")]
    pub delete_tries: Option<u32>,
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

/// A store's name in [`VoiceRecordingsSet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreName {
    /// [`RecordingsStore::Database`].
    Database,
    /// [`RecordingsStore::Location`].
    Location,
}

impl VoiceRecordingsSet {
    /// The first of the location's keys given; `None`: none is.
    fn of_a_location(&self) -> Option<&'static str> {
        [
            ("location", self.location.is_some()),
            ("folder", self.folder.is_some()),
            ("site", self.site.is_some()),
            ("uploads", self.uploads.is_some()),
            ("retry_min_s", self.retry_min_s.is_some()),
            ("retry_max_s", self.retry_max_s.is_some()),
            ("timeout_s", self.timeout_s.is_some()),
            ("delete_tries", self.delete_tries.is_some()),
        ]
        .into_iter()
        .find_map(|(name, given)| given.then_some(name))
    }

    /// The location's keys given set in `to`.
    fn set_in(&self, to: &mut RecordingsLocation) {
        if let Some(v) = &self.location {
            to.location = v.trim().to_owned();
        }
        if let Some(v) = &self.folder {
            to.folder = v.trim().trim_matches('/').to_owned();
        }
        if let Some(v) = &self.site {
            to.site = Some(v.trim().to_owned());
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
    }

    /// The settings given set in `to`. A store named takes the place of the one before; the
    /// location's keys are set over those before (the ones left out as they were), and are
    /// refused for the database.
    pub fn apply(&self, to: &mut VoiceRecordings) -> io::Result<()> {
        let location = match (self.store, self.of_a_location()) {
            (Some(StoreName::Database), Some(key)) => {
                return Err(refused(key, "given for a store that isn't a location"));
            }
            (Some(StoreName::Database), None) => {
                to.store = RecordingsStore::Database;
                false
            }
            (Some(StoreName::Location), _) => true,
            (None, Some(key)) if to.store == RecordingsStore::Database => {
                return Err(refused(
                    "store",
                    &format!("{key} given: name the store \"location\""),
                ));
            }
            (None, given) => given.is_some(),
        };
        if location {
            let mut l = match &to.store {
                RecordingsStore::Location(l) => l.clone(),
                RecordingsStore::Database => RecordingsLocation::default(),
            };
            self.set_in(&mut l);
            to.store = RecordingsStore::Location(l);
        }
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(v: serde_json::Value) -> VoiceRecordingsSet {
        serde_json::from_value(v).unwrap()
    }

    fn with(l: RecordingsLocation) -> VoiceRecordings {
        VoiceRecordings {
            store: RecordingsStore::Location(l),
            ..Default::default()
        }
    }

    fn nas() -> RecordingsLocation {
        RecordingsLocation {
            location: "loc-nas".into(),
            ..Default::default()
        }
    }

    /// The database needs nothing, a location its id; anything out of range is refused by
    /// its field.
    #[test]
    fn a_wrong_setting_is_refused_by_its_field() {
        VoiceRecordings::default().check().unwrap();
        with(nas()).check().unwrap();
        // (Its top.)
        with(RecordingsLocation {
            folder: String::new(),
            ..nas()
        })
        .check()
        .unwrap();
        let refused = |field: &str, l: RecordingsLocation| {
            let e = with(l).check().expect_err(field).to_string();
            let named = format!("voice_recordings.{field}: ");
            assert!(e.starts_with(&named), "{field}: {e}");
        };
        refused("location", RecordingsLocation::default());
        refused(
            "folder",
            RecordingsLocation {
                folder: "../other".into(),
                ..nas()
            },
        );
        refused(
            "site",
            RecordingsLocation {
                site: Some(" ".into()),
                ..nas()
            },
        );
        refused(
            "uploads",
            RecordingsLocation {
                uploads: 0,
                ..nas()
            },
        );
        refused(
            "retry_max_s",
            RecordingsLocation {
                retry_max: Duration::from_secs(1),
                ..nas()
            },
        );
        refused(
            "timeout_s",
            RecordingsLocation {
                timeout: Duration::from_secs(1),
                ..nas()
            },
        );
        refused(
            "delete_tries",
            RecordingsLocation {
                delete_tries: 0,
                ..nas()
            },
        );
    }

    /// The JSON form: both spellings, what is left out as it was, an unknown store or key
    /// refused as read, a location's keys refused for the database.
    #[test]
    fn the_json_form_sets_the_store() {
        let mut v = VoiceRecordings::default();
        set(
            json!({"store": "location", "location": "loc-nas", "retryMinS": 9,
            "delete_tries": 5}),
        )
        .apply(&mut v)
        .unwrap();
        v.check().unwrap();
        assert_eq!(
            (v.store.name(), v.store.location()),
            ("location", Some("loc-nas"))
        );
        assert!(v.store.leaves_folder_out());
        assert_eq!(
            v.store,
            RecordingsStore::Location(RecordingsLocation {
                retry_min: Duration::from_secs(9),
                delete_tries: 5,
                ..nas()
            })
        );
        // Another folder alone: the rest stays.
        set(json!({"folder": "/clips/voice/"}))
            .apply(&mut v)
            .unwrap();
        let RecordingsStore::Location(l) = &v.store else {
            panic!("{v:?}");
        };
        assert_eq!(
            (l.location.as_str(), l.folder.as_str()),
            ("loc-nas", "clips/voice")
        );
        assert_eq!(l.delete_tries, 5);
        set(json!({"store": "database"})).apply(&mut v).unwrap();
        assert_eq!((v.store.name(), v.store.location()), ("database", None));
        assert!(!v.store.leaves_folder_out());

        for refused in [
            json!({"location": "loc-nas"}),
            json!({"store": "database", "folder": "x"}),
        ] {
            assert!(set(refused.clone()).apply(&mut v).is_err(), "{refused}");
            assert_eq!(v.store, RecordingsStore::Database);
        }
        for unknown in [
            json!({"store": "tape"}),
            json!({"store": "folder"}),
            json!({"store": "location", "bucket": "x"}),
        ] {
            let r = serde_json::from_value::<VoiceRecordingsSet>(unknown.clone());
            assert!(r.is_err(), "{unknown}");
        }
    }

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
        set(json!({"transcripts": {"threads": 4}}))
            .apply(&mut v)
            .unwrap();
        assert_eq!(v.transcripts.threads, 4);
        set(json!({"transcripts": {"inProcess": true}}))
            .apply(&mut v)
            .unwrap();
        assert_eq!((v.transcripts.threads, v.transcripts.in_process), (4, true));
    }
}
