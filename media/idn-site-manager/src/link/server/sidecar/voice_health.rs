//! Voice's part of the health that the Site Manager knows itself: how its recordings do. (How
//! Voice keeps its messages and settings: [`idn_voice_server::health`].)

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

/// Voice in a program of its own, in the health ([`Health::voice_elsewhere`]; the napi
/// binding's `VoiceElsewhere`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceElsewhere {
    /// It is heard now (it asks every few seconds).
    pub reached: bool,
    /// When it was last heard since this start (ms); `None`: not yet.
    pub heard_ms: Option<u64>,
}
