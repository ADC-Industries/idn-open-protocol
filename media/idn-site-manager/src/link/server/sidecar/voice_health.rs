//! Voice's part of the health: how it keeps its recordings, messages and settings, and what
//! is wrong with them.

/// Voice's recordings in the health ([`Health::voice_recordings`]; the napi binding's
/// `VoiceRecordingsHealth`, held to its index.d.ts by `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceRecordingsHealth {
    /// `database` or `location`.
    pub store: String,
    /// The storage location's id; `None` for the database.
    pub location: Option<String>,
    /// How the location does here, whatever uses it (`never_used`, `ok` and so on, as
    /// `storage.locations` gives a location's health); `None` for the database.
    pub state: Option<String>,
    /// Recordings on disk waiting to be sent to the location (those being sent too).
    pub waiting: u64,
    /// Their files' bytes.
    pub waiting_bytes: u64,
    /// The last failure of a recording's sending or removal, until one works again (never a
    /// sign-in).
    pub last_error: Option<String>,
    /// Recordings sent to the location since the start.
    pub uploaded: u64,
    /// Files a removal couldn't take out of the location (refused at every try, as by an
    /// object lock), left there, since the start.
    pub delete_failed: u64,
    /// Files of removed recordings still to be taken out of the location they were put in:
    /// tried again until it can be reached.
    pub delete_waiting: u64,
}

/// Voice itself in the health ([`Health::voice`]; the napi binding's `VoiceHealth`, held to
/// its index.d.ts by `crate::dts`). No error's text: a store's may name its database;
/// Voice's own status and the log have it.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceHealth {
    /// What is switched on for the site.
    pub features: crate::VoiceFeatures,
    pub store: VoiceStoreHealth,
    /// The site's Voice settings can't be read: Voice runs on the defaults and removes no
    /// recording by itself until they can.
    pub settings_unread: bool,
    /// Messages, recordings' entries, SOS records, notes and listens that can't be read
    /// (damaged, or written by a newer version), at the retention's last look: it leaves them
    /// where they are.
    pub records_unread: u64,
    pub set_aside: VoiceSetAside,
    /// Recordings whose sound ends before their talk did, since the start: the disk didn't take
    /// the file whole, or the program was killed during the talk and the recording was listed
    /// at this start (`cut_short` in Voice's list).
    pub recordings_cut_short: u64,
    /// What is wrong now, of the above and the recordings' disk; empty: nothing.
    pub problems: Vec<VoiceProblem>,
}

/// How writing to Voice's store goes ([`VoiceHealth::store`]; the napi binding's
/// `VoiceStoreHealth`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceStoreHealth {
    /// Messages, recordings' entries and SOS records not written yet.
    pub waiting: u64,
    /// Since when writing fails (ms); `None` while it works.
    pub failing_since_ms: Option<i64>,
    /// Recordings' entries and SOS records lost since the start: more waited than is kept.
    pub lost: u64,
}

/// What Voice can't read of what it keeps.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Unread {
    /// The site's settings.
    pub settings: bool,
    /// Records, as [`VoiceHealth::records_unread`] counts them.
    pub records: u64,
}

/// Recordings' files that no entry names, kept aside ([`VoiceHealth::set_aside`]; the napi
/// binding's `VoiceSetAside`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceSetAside {
    /// Kept in `voice/rec/unlisted/` now.
    pub files: u64,
    pub bytes: u64,
    /// Moved there at this start.
    pub moved: u64,
}

/// One thing wrong with Voice ([`VoiceHealth::problems`]; the napi binding's
/// `VoiceProblem`), as `idn_web::problems` writes one.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceProblem {
    /// `voice_store_failing`, `voice_entries_lost`, `voice_settings_unread`,
    /// `voice_records_unread`, `voice_files_set_aside`, `voice_guests_unrecorded` or
    /// `disk_low`.
    pub problem: &'static str,
    /// `error` or `warning`.
    pub level: &'static str,
    pub text: String,
    /// `disk_low`'s: the recordings' folder on this machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `disk_low`'s: what is left on its disk, GB (to a tenth) and bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_gb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
}

impl VoiceHealth {
    /// The health of a Voice with `features` on, whose writing goes as `writes` says.
    pub(crate) fn of(
        features: crate::VoiceFeatures,
        writes: &idn_voice::store::WriteStatus,
        unread: Unread,
        aside: idn_voice::hub::SetAside,
        recordings_cut_short: u64,
        disk: Option<idn_voice::record::DiskLow>,
        guests_unrecorded: &[serde_json::Value],
    ) -> VoiceHealth {
        let mut problems = Vec::new();
        let mut wrong = |problem, level, text| {
            problems.push(VoiceProblem {
                problem,
                level,
                text,
                path: None,
                free_gb: None,
                free_bytes: None,
            });
        };
        if writes.failing_since_ms.is_some() {
            wrong(
                "voice_store_failing",
                "error",
                format!(
                    "Voice can't write to its store: {} entries wait (tried again until it \
                     works; the log says why)",
                    writes.waiting
                ),
            );
        }
        if writes.lost > 0 {
            wrong(
                "voice_entries_lost",
                "error",
                format!(
                    "Voice lost {} recordings' entries and SOS records since its start: too \
                     much waited for its store",
                    writes.lost
                ),
            );
        }
        if unread.settings {
            wrong(
                "voice_settings_unread",
                "warning",
                "Voice's settings can't be read: it runs on the defaults and removes no \
                 recording by itself"
                    .into(),
            );
        }
        if unread.records > 0 {
            wrong(
                "voice_records_unread",
                "warning",
                format!(
                    "{} of Voice's records can't be read (damaged, or written by a newer \
                     version): they are left where they are, whatever their age",
                    unread.records
                ),
            );
        }
        if aside.files > 0 {
            wrong(
                "voice_files_set_aside",
                "warning",
                format!(
                    "{} recordings without an entry were moved to voice/rec/unlisted: each is \
                     deleted for good once it was there for the site's `keep_days` (0: never)",
                    aside.files
                ),
            );
        }
        if !guests_unrecorded.is_empty() {
            let limits: Vec<&str> = guests_unrecorded
                .iter()
                .filter_map(|l| l["limit"].as_str())
                .collect();
            wrong(
                "voice_guests_unrecorded",
                "warning",
                format!(
                    "guests' talk isn't recorded any more today where a limit is reached: {} \
                     (they can still talk)",
                    limits.join(", ")
                ),
            );
        }
        if let Some(d) = disk {
            // (The switcher's and the desk's fields for theirs.)
            let gb = (d.free as f64 / 1e8).round() / 10.0;
            problems.push(VoiceProblem {
                problem: "disk_low",
                level: d.level,
                text: format!("the recordings' disk is almost full ({gb:.1} GB left)"),
                path: Some(d.path.to_string_lossy().into_owned()),
                free_gb: Some(gb),
                free_bytes: Some(d.free),
            });
        }
        VoiceHealth {
            features,
            store: VoiceStoreHealth {
                waiting: writes.waiting,
                failing_since_ms: writes.failing_since_ms,
                lost: writes.lost,
            },
            settings_unread: unread.settings,
            records_unread: unread.records,
            set_aside: VoiceSetAside {
                files: aside.files,
                bytes: aside.bytes,
                moved: aside.moved,
            },
            recordings_cut_short,
            problems,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is wrong with Voice is a problem each, without the store's own error (it may
    /// name the database); recordings cut short are only counted.
    #[test]
    fn voices_health_names_what_is_wrong_without_the_stores_error() {
        use idn_voice::{hub::SetAside, store::WriteStatus};
        let of =
            |w: &WriteStatus, unread: Unread, aside, cut, disk, guests: &[serde_json::Value]| {
                let on = crate::VoiceFeatures {
                    voice: true,
                    messaging: false,
                    data: true,
                };
                serde_json::to_value(VoiceHealth::of(on, w, unread, aside, cut, disk, guests))
                    .unwrap()
            };
        let well = of(
            &WriteStatus::default(),
            Unread::default(),
            SetAside::default(),
            3,
            None,
            &[],
        );
        assert_eq!(
            well["features"],
            serde_json::json!({"voice": true, "messaging": false, "data": true})
        );
        assert_eq!(well["problems"], serde_json::json!([]));
        assert_eq!(well["recordings_cut_short"], 3);
        assert_eq!(well["records_unread"], 0);
        assert!(well["store"]["failing_since_ms"].is_null());
        let writes = WriteStatus {
            waiting: 7,
            failing_since_ms: Some(1_000),
            last_error: Some("postgres://idn:hunter2@db.example.com/idn refused".into()),
            lost: 2,
        };
        let aside = SetAside {
            files: 4,
            bytes: 900,
            moved: 1,
        };
        let disk = idn_voice::record::DiskLow {
            level: "warning",
            path: "/data/voice/rec".into(),
            free: 4_040_000_000,
        };
        let guests = [
            serde_json::json!({"limit": "guest_record_all_min", "since_ms": 5}),
            serde_json::json!({"limit": "guest_record_channel_min", "since_ms": 4}),
        ];
        let unread = Unread {
            settings: true,
            records: 5,
        };
        let v = of(&writes, unread, aside, 0, Some(disk), &guests);
        let problems: Vec<(&str, &str)> = v["problems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["problem"].as_str().unwrap(), p["level"].as_str().unwrap()))
            .collect();
        assert_eq!(
            problems,
            [
                ("voice_store_failing", "error"),
                ("voice_entries_lost", "error"),
                ("voice_settings_unread", "warning"),
                ("voice_records_unread", "warning"),
                ("voice_files_set_aside", "warning"),
                ("voice_guests_unrecorded", "warning"),
                ("disk_low", "warning"),
            ]
        );
        assert_eq!(
            v["store"],
            serde_json::json!({"waiting": 7, "failing_since_ms": 1_000, "lost": 2})
        );
        assert_eq!(
            v["set_aside"],
            serde_json::json!({"files": 4, "bytes": 900, "moved": 1})
        );
        assert_eq!(v["settings_unread"], true);
        assert_eq!(v["records_unread"], 5);
        let aside = v["problems"][4]["text"].as_str().unwrap();
        assert!(
            aside.contains("deleted") && aside.contains("keep_days"),
            "{aside}"
        );
        assert_eq!(
            v["problems"][6],
            serde_json::json!({"problem": "disk_low", "level": "warning",
                "text": "the recordings' disk is almost full (4.0 GB left)",
                "path": "/data/voice/rec", "free_gb": 4.0, "free_bytes": 4_040_000_000u64})
        );
        assert!(v["problems"][0].get("path").is_none());
        let guests = v["problems"][5]["text"].as_str().unwrap();
        assert!(
            guests.contains("guest_record_all_min, guest_record_channel_min"),
            "{guests}"
        );
        let text = v.to_string();
        assert!(
            !text.contains("hunter2") && !text.contains("db.example.com"),
            "{text}"
        );
    }
}
