//! What Voice keeps (§V.1): channels, the site's settings, messages, the recordings' index
//! and users' settings, in one store (idn-store.md): the `voice.redb` file in the Site
//! Manager's `voice/` folder, or one the host program gives it (a schema of its Postgres);
//! the recordings themselves are files in that folder (`record.rs`).

use crate::transcripts::Transcript;
use ended::Ended;
pub use idn_common::listened::{Listened, ListenedPage, ListenedPick};
use idn_common::sync::LockOk as _;
use idn_store::Table;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use writer::{DISK_AWAY, Entry, Job, Recorded, Shared};

mod ages;
mod bucket;
mod ended;
mod handsets;
mod messages;
mod prune;
mod settings;
mod timeline;
mod transcripts;
mod transmissions;
mod writer;
pub(crate) use ages::{Ages, Numbers};
pub use messages::{direct, in_channel};
pub use settings::FORMER_PREFIX;
pub use writer::{WAITING_FILE, WriteSettings, WriteStatus};

const CHANNELS: Table<u32, [u8]> = Table::new("channels");
const META: Table<str, [u8]> = Table::new("meta");
/// Messages by conversation (`c:ID` a channel, `d:A\nB` two users, names sorted) and
/// sequence: the key is the conversation, a NUL, the sequence (u64 BE).
const MESSAGES: Table<[u8], [u8]> = Table::new("messages");
const TRANSMISSIONS: Table<u64, [u8]> = Table::new("transmissions");
const USERS: Table<str, [u8]> = Table::new("users");
/// Handsets by id (§V.13).
const HANDSETS: Table<str, [u8]> = Table::new("handsets");
/// People the site's program signed in, by its id for them (§V.13).
const PEOPLE: Table<str, [u8]> = Table::new("people");
/// Recordings still to be sent to the site's bucket, by transmission id: marked in the
/// write that indexes each one while a bucket is set, taken off once its upload is
/// confirmed (or the recording is gone). What is marked is sent again after a restart. Its
/// value: where it is being put ([`Store::clip_upload_to`]; empty: not tried yet), as an
/// object may be there though its entry doesn't say so.
const CLIP_UPLOADS: Table<u64, [u8]> = Table::new("clip_uploads");
/// Objects still to be removed, by key and place ([`ClipAt::mark_key`]), each with where it
/// was put ([`ClipPlace`] as JSON; empty: not noted): marked in the write that forgets their
/// recording, taken off once that place confirms the removal.
const CLIP_DELETES: Table<str, [u8]> = Table::new("clip_deletes");
/// Who listened to which recording, by number ([`Listened`]): kept the site's
/// `listened_keep_days`, also once the recording is gone.
const LISTENED: Table<u64, [u8]> = Table::new("listened");
/// SOS alerts, raised and acknowledged, by number ([`SosRecord`]): kept the site's
/// `keep_days`.
const SOS_LOG: Table<u64, [u8]> = Table::new("sos_log");
/// Notes the site's program puts on the recordings' timeline, by number ([`Note`]): kept
/// the site's `keep_days`.
const NOTES: Table<u64, [u8]> = Table::new("notes");
/// Transcripts of recordings ([`Transcript`]), one a language: the key is the recording's
/// id (u64 BE) then the language's code. Removed with their recording (in the same write),
/// kept as long as it is.
const TRANSCRIPTS: Table<[u8], [u8]> = Table::new("transcripts");
/// Recordings' waveforms ([`Peaks`]), by transmission id: read only when they are asked for
/// (in the entries, every list and search read and parsed up to 200 kB each). An entry
/// written before they had this table carries its own ([`Transmission::peaks`]), used while
/// there is none here. Removed with their recording (in the same write).
const PEAKS: Table<u64, [u8]> = Table::new("peaks");

/// Records the clean-up removes in one write at most: a talk's entry or a message waits for
/// one such write, never for the whole clean-up.
const PRUNE_BATCH: usize = 100;

/// Every table of Voice's store, for a program moving an old `voice.redb` into its own
/// store (`idn_store::snapshot::move_from_redb`).
pub const TABLES: &[&dyn idn_store::snapshot::AnyTable] = &[
    &CHANNELS,
    &META,
    &MESSAGES,
    &TRANSMISSIONS,
    &USERS,
    &HANDSETS,
    &PEOPLE,
    &CLIP_UPLOADS,
    &CLIP_DELETES,
    &LISTENED,
    &SOS_LOG,
    &NOTES,
    &TRANSCRIPTS,
    &PEAKS,
];

fn db_err(e: impl std::fmt::Display) -> io::Error {
    idn_common::err::other(e)
}

/// A number kept in `meta` (u64 little-endian); 0 when missing or damaged.
fn meta_u64(v: Option<Vec<u8>>) -> u64 {
    v.and_then(|v| <[u8; 8]>::try_from(v.as_slice()).ok())
        .map(u64::from_le_bytes)
        .unwrap_or(0)
}

/// A text message (§V.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub seq: u64,
    pub conv: String,
    pub from: String,
    pub text: String,
    pub time_ms: i64,
    /// The handset it came from, when a handset sent it (`from` is its driver then, §V.13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handset: Option<String>,
    /// Who sent it when that isn't `from` (a handset's key, `driver:…`, §V.13.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_id: Option<String>,
    /// The handset's id, when a handset sent it (`handset` is its name then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handset_id: Option<String>,
    /// In a dispatch line (§V.4): the driver's key whose conversation it is in, and their
    /// name; none for one to the whole line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_name: Option<String>,
}

/// The driver a dispatch line's conversation is with (§V.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    /// Their key, as `talkers` gives it.
    pub key: String,
    /// Their name when it was said.
    pub name: String,
}

/// A recording's waveform: a (lowest, highest) pair of signed bytes (full scale ±127) for
/// every `48000 / per_s` samples of its sound, base64 (low, high, low, high, …).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peaks {
    /// Pairs a second.
    pub per_s: u32,
    pub pairs: String,
}

/// Where a recording's sound was put: a folder in one of the host's storage locations.
/// Noted with each recording, so a later change of the setting doesn't lose it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ClipPlace {
    /// The location's id.
    pub location: String,
    /// The folder in it (empty: its top).
    pub folder: String,
}

impl std::fmt::Display for ClipPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the storage location {:?} (folder {:?})",
            self.location, self.folder
        )
    }
}

/// A recording's object: its key, and where it was put (none: never noted).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClipAt {
    pub key: String,
    pub place: Option<ClipPlace>,
}

/// What a recording about to be put in the bucket is told ([`Store::clip_upload_to`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PutTo {
    /// Go on.
    Go,
    /// Go on; an earlier try's object elsewhere is marked to be removed.
    Moved,
    /// Not yet: an object there is still to be removed, which would take the new one.
    Wait,
}

/// A recorded transmission (§V.7).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Transmission {
    pub id: u64,
    /// The channel it went into, or none for a user's own (instant talk, a call).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<u32>,
    /// The users it went to, for one not in a channel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<String>,
    pub from: String,
    pub start_ms: i64,
    pub end_ms: i64,
    /// Opus frames recorded.
    pub frames: u32,
    /// The handset it came from, when a handset talked (`from` is its driver then, §V.13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handset: Option<String>,
    /// Who talked when that isn't `from` (a handset's key, `driver:…`, §V.13.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_id: Option<String>,
    /// Its sound's object in the site's bucket (an Ogg Opus file), set once the upload is
    /// confirmed; none while its sound is on this machine's disk only. Kept, not worked
    /// out again: the key names the channel as it was called then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    /// That object's size, bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_bytes: Option<u64>,
    /// Where that object was put, noted with it. None with an `object`: a recording of a
    /// version that didn't note it, looked for in the store in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<ClipPlace>,
    /// The handset's id, when a handset talked (`handset` is its name as it was then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handset_id: Option<String>,
    /// Its waveform, made once its talk ended (or when asked, for one from before): given by
    /// [`Store::transmission_with_peaks`] and [`Store::transmissions_with_peaks`]. It is kept
    /// by itself, not in the entry; one written before that has it here in every read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peaks: Option<Peaks>,
    /// Its integrated loudness, LUFS (one decimal); none for silence, or a talk shorter
    /// than 400 ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_db: Option<f32>,
    /// Kept whatever the retention, and not removed until unprotected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub protected: bool,
    /// Who protected it, and when (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_ms: Option<i64>,
    /// Whether its waveform and loudness were worked out (`loudness_db` may be none for
    /// silence all the same).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub analysed: bool,
    /// The languages of the transcripts kept of it, sorted (each in [`Store::transcript`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcripts: Vec<String>,
    /// Its file couldn't be written to the end (a full disk, the program ended during the
    /// talk): it holds the talk up to its last whole packet, where `end_ms` is. Or packets
    /// of the talk were left out of it (the disk too slow, the recording at its largest).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut_short: bool,
    /// In a dispatch line (§V.4): the driver's key whose conversation it is in, and their
    /// name as it was then; none for an announcement to the whole line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_name: Option<String>,
}

/// What an SOS came from: a handset, or a person the site's program signed in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SosFrom {
    Handset {
        handset_id: String,
        /// Its name then.
        handset: String,
        /// Its driver's id, if one was on it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        driver: Option<String>,
    },
    Person {
        /// The program's id for them.
        person_id: String,
        /// Their name then.
        person: String,
    },
}

impl SosFrom {
    /// The handset's id, for a handset's.
    pub fn handset_id(&self) -> Option<&str> {
        match self {
            SosFrom::Handset { handset_id, .. } => Some(handset_id),
            SosFrom::Person { .. } => None,
        }
    }

    /// Whether `other` is the same handset or person, whatever its name or driver.
    pub fn is_same(&self, other: &SosFrom) -> bool {
        match (self, other) {
            (SosFrom::Handset { handset_id: a, .. }, SosFrom::Handset { handset_id: b, .. })
            | (SosFrom::Person { person_id: a, .. }, SosFrom::Person { person_id: b, .. }) => {
                a == b
            }
            _ => false,
        }
    }
}

/// An SOS alert as kept: raised, and acknowledged once it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SosRecord {
    /// Its number in the log.
    pub key: u64,
    /// The alert's number while it was open.
    pub alert: u64,
    /// The handset or the person it came from.
    #[serde(flatten)]
    pub raised: SosFrom,
    /// Who pressed it (the handset's driver's name, or the handset's; the person's).
    pub from: String,
    /// ... for good: `driver:…`, `handset:…` or `person:…`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_id: Option<String>,
    pub first_ms: i64,
    /// Its last press.
    pub time_ms: i64,
    pub count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// When it was acknowledged, and by whom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

/// A note the site's program put on the recordings' timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub id: u64,
    /// `note`, or the program's own word for it.
    pub kind: String,
    pub at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<i64>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<u32>,
    /// Who put it there.
    pub by: String,
    pub made_ms: i64,
}

/// Who a message is from: `from` the name shown (a handset's driver's), `from_id` their
/// key, `handset` the handset's name and `handset_id` its id; `conversation` whose it is, in a
/// dispatch line.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sender<'a> {
    pub from: &'a str,
    pub from_id: Option<&'a str>,
    pub handset: Option<&'a str>,
    pub handset_id: Option<&'a str>,
    pub conversation: Option<&'a Conversation>,
}

/// What [`Store::remove_unprotected`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum Removal {
    /// Removed: what it was.
    Gone(Box<Transmission>),
    /// Kept: it is protected.
    Protected,
    /// There was none.
    Missing,
}

/// Which transmissions [`Store::transmissions`] gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// Started at or after this (ms).
    pub since_ms: i64,
    /// Started before this (ms); `None`: any time.
    pub until_ms: Option<i64>,
    /// Only ids below this (paging back from the last one given).
    pub before_id: Option<u64>,
    /// At most this many, the newest.
    pub limit: usize,
    /// Newest first; else oldest first.
    pub newest_first: bool,
    /// At most this many entries looked at, the newest, matching or not.
    pub look_at: usize,
}

impl Default for Pick {
    fn default() -> Self {
        Pick {
            since_ms: 0,
            until_ms: None,
            before_id: None,
            limit: usize::MAX,
            newest_first: false,
            look_at: usize::MAX,
        }
    }
}

/// The recordings whose sound is a file on this machine (their entries name no object),
/// as the entries say: read once at the start, then followed. For a host that copies
/// Voice's folder, which asks which of its files are still needed. Cheap to clone; it stays
/// as it was last once Voice stops.
#[derive(Clone, Default)]
pub struct SoundsHere(Arc<Mutex<Option<BTreeSet<u64>>>>);

impl SoundsHere {
    /// Whether recording `id`'s sound is here; `None`: the entries couldn't be read yet.
    pub fn has(&self, id: u64) -> Option<bool> {
        self.0.lock_ok().as_ref().map(|s| s.contains(&id))
    }

    /// `id`'s entry is made, its sound here. (Before the entries are read: they say.)
    fn add(&self, id: u64) {
        if let Some(s) = self.0.lock_ok().as_mut() {
            s.insert(id);
        }
    }

    /// Those of `ids` were removed, or are elsewhere now.
    fn forget(&self, ids: impl IntoIterator<Item = u64>) {
        if let Some(s) = self.0.lock_ok().as_mut() {
            for id in ids {
                s.remove(&id);
            }
        }
    }
}

pub struct Store {
    kv: idn_store::Store,
    /// The next message and transmission numbers, given here at once; written down with
    /// what has them. (The recordings' writer takes transmissions' too, [`Store::numbers`].)
    next_message: AtomicU64,
    next_transmission: Arc<AtomicU64>,
    /// The next SOS record's number ([`SosRecord::key`]), given at once.
    next_sos: AtomicU64,
    /// The writer: messages and transmissions are written down on a thread of their own,
    /// so that a talk's start or end or a message never waits for the disk in the hub's
    /// lock; what reads them waits for what was handed in before. What the store can't
    /// take is kept and tried again, in order ([`WriteSettings`]).
    writer: Mutex<Option<mpsc::Sender<Job>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The recordings that ended, waited for on a thread of their own until their files are
    /// closed; their entries go to the writer from there.
    ended: Mutex<Option<mpsc::Sender<Ended>>>,
    ended_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Told each recording the writer indexed, once written ([`Store::on_recorded`]).
    recorded: Recorded,
    /// Told it too, whatever the store of the sound ([`Store::on_indexed`]).
    indexed: Recorded,
    /// [`Store::sounds_here`].
    here: SoundsHere,
    /// What waits to be written, and how the writing goes ([`Store::write_status`]).
    shared: Arc<Shared>,
    /// [`WriteSettings::waiting_max`].
    waiting_max: u64,
    /// [`WriteSettings::flush_wait`].
    flush_wait: std::time::Duration,
    /// Records the retention couldn't read, by table ([`Store::records_unread`]).
    unread: Mutex<BTreeMap<&'static str, u64>>,
    /// The clock was looked at since the start ([`Store::look_at_ages`]).
    looked: AtomicBool,
    /// Which of the next writes of a handset's or a person's record fails, counted down
    /// (0: none).
    #[cfg(test)]
    fail_record: std::sync::atomic::AtomicU32,
    log_name: Option<String>,
}

impl Store {
    /// Voice's own redb file, `dir/voice.redb` (the folder made if missing).
    pub fn open(dir: &Path, log_name: Option<String>) -> io::Result<Store> {
        Store::open_with(dir, log_name, WriteSettings::default())
    }

    /// [`open`](Self::open), what can't be written at once kept as `writes` says.
    pub fn open_with(
        dir: &Path,
        log_name: Option<String>,
        writes: WriteSettings,
    ) -> io::Result<Store> {
        std::fs::create_dir_all(dir)?;
        let kv = idn_store::Store::open_redb(&dir.join("voice.redb"))?;
        Store::open_store_with(kv, Some(dir), log_name, writes)
    }

    /// Voice in a store the host program gives it (a redb file, or a schema of the host's
    /// Postgres: `Backend::sibling(…, "voice")`).
    pub fn open_store(kv: idn_store::Store, log_name: Option<String>) -> io::Result<Store> {
        Store::open_store_with(kv, None, log_name, WriteSettings::default())
    }

    /// [`open_store`](Self::open_store), what can't be written at once kept as `writes`
    /// says, also in [`WAITING_FILE`] in Voice's folder `dir` (none: in memory alone). What
    /// that file holds from before is written once asked ([`Store::take_up_waiting`]).
    pub fn open_store_with(
        kv: idn_store::Store,
        dir: Option<&Path>,
        log_name: Option<String>,
        writes: WriteSettings,
    ) -> io::Result<Store> {
        kv.write(|w| {
            w.create_table(CHANNELS)?;
            w.create_table(META)?;
            w.create_table(MESSAGES)?;
            w.create_table(TRANSMISSIONS)?;
            w.create_table(USERS)?;
            w.create_table(HANDSETS)?;
            w.create_table(PEOPLE)?;
            w.create_table(CLIP_UPLOADS)?;
            w.create_table(CLIP_DELETES)?;
            w.create_table(LISTENED)?;
            w.create_table(SOS_LOG)?;
            w.create_table(NOTES)?;
            w.create_table(TRANSCRIPTS)?;
            w.create_table(PEAKS)
        })?;
        let (next_message, next_transmission, next_sos) = kv.read(|r| {
            let get = |k: &str| -> io::Result<u64> { Ok(meta_u64(r.get(META, k)?).max(1)) };
            Ok((
                get("next_message")?,
                get("next_transmission")?,
                get("next_sos")?,
            ))
        })?;
        // The numbers of what still waits from before are taken.
        let waited = dir
            .map(|d| writer::waiting_in(d, log_name.as_deref()))
            .unwrap_or_default();
        let (mut next_message, mut next_transmission, mut next_sos) =
            (next_message, next_transmission, next_sos);
        for e in &waited.entries {
            match e {
                Entry::Message(m) => next_message = next_message.max(m.seq + 1),
                Entry::Transmission(t) | Entry::Recorded(t) => {
                    next_transmission = next_transmission.max(t.id + 1);
                }
                Entry::Sos(r) => next_sos = next_sos.max(r.key + 1),
            }
        }
        let (waiting_max, flush_wait) = (writes.waiting_max, writes.flush_wait);
        let w = writer::Writer::new(
            kv.clone(),
            writes,
            dir.map(Path::to_path_buf),
            log_name.clone(),
            waited,
        );
        let (recorded, indexed, shared) = (w.to_send.clone(), w.to_tell.clone(), w.shared.clone());
        let here = w.here.clone();
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("idn-voice-store".into())
            .spawn(move || w.run(rx))?;
        let (ended, ended_rx) = mpsc::channel();
        let (to_writer, counted) = (tx.clone(), shared.clone());
        let ended_thread = std::thread::Builder::new()
            .name("idn-voice-ended".into())
            .spawn(move || ended::run(&ended_rx, &to_writer, &counted))?;
        Ok(Store {
            kv,
            next_message: AtomicU64::new(next_message),
            next_transmission: Arc::new(AtomicU64::new(next_transmission)),
            next_sos: AtomicU64::new(next_sos),
            writer: Mutex::new(Some(tx)),
            thread: Mutex::new(Some(thread)),
            ended: Mutex::new(Some(ended)),
            ended_thread: Mutex::new(Some(ended_thread)),
            recorded,
            indexed,
            here,
            shared,
            waiting_max,
            flush_wait,
            unread: Mutex::default(),
            looked: AtomicBool::new(false),
            #[cfg(test)]
            fail_record: Default::default(),
            log_name,
        })
    }

    /// `f` is told each recording's id once its entry is written (on the store's writer
    /// thread: it must not wait), and from now on each recording indexed is marked to be
    /// sent to the bucket in the same write ([`Store::clip_uploads`]). Set once (a second
    /// call does nothing): when the recordings go to a bucket.
    pub fn on_recorded(&self, f: impl Fn(u64) + Send + Sync + 'static) {
        let _ = self.recorded.set(Box::new(f));
    }

    /// `f` is told each recording's id once its entry is written, wherever its sound is
    /// kept (on the store's writer thread: it must not wait). Set once: the recordings'
    /// waveform and loudness are made from it.
    pub fn on_indexed(&self, f: impl Fn(u64) + Send + Sync + 'static) {
        let _ = self.indexed.set(Box::new(f));
    }

    /// `j` to the writer; `false` once the store is closing.
    fn hand(&self, j: Job) -> bool {
        self.writer
            .lock_ok()
            .as_ref()
            .is_some_and(|w| w.send(j).is_ok())
    }

    /// Room for a recording's entry or an SOS record of `size` bytes: twice what messages
    /// are held to, so that full of messages there is room for these. `false`: it is lost
    /// (counted, said).
    fn room_kept(&self, size: u64, what: &str) -> bool {
        let took = self.shared.room(size, self.waiting_max.saturating_mul(2));
        if !took {
            let n = self.shared.lose();
            crate::log_as(
                self.log_name.as_deref(),
                &format!("voice: {what} lost: too much waits for the store ({n} lost so far)"),
            );
        }
        took
    }

    /// What was left unwritten at the last stop ([`WAITING_FILE`]) handed to the writer
    /// now, ahead of what is handed in from here on. Once, after the hooks are set
    /// ([`Store::on_recorded`]): recordings among it are told to them.
    pub fn take_up_waiting(&self) {
        self.hand(Job::TakeUp);
    }

    /// How the writing goes: what waits, and why while it fails.
    pub fn write_status(&self) -> WriteStatus {
        self.shared.status()
    }

    /// Waits until what was handed to the writer is written; `Err` when it can't be now
    /// (it is kept and tried again), or not within [`WriteSettings::flush_wait`]. A change
    /// to what is kept needs it written first; a read goes on without what waits.
    ///
    /// A recording whose file is still being closed counts as handed in: it is waited for.
    /// Once the recordings' disk was found not to answer, only the rest is, and the answer
    /// is an error at once, until it does.
    pub fn flush(&self) -> io::Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        let away = self.shared.disk_away();
        let files = self.shared.files_open() && !away;
        if files {
            if let Some(ended) = self.ended.lock_ok().as_ref() {
                let _ = ended.send(Ended::Flush(tx));
            }
        } else {
            self.hand(Job::Flush(tx));
        }
        match rx.recv_timeout(self.flush_wait) {
            Ok(Ok(())) if away => Err(db_err(format!("not written yet: {DISK_AWAY}"))),
            Ok(r) => r.map_err(|e| db_err(format!("not written yet: {e}"))),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(db_err("the store is closing")),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if files && self.shared.disk_is_away() {
                    crate::log_as(
                        self.log_name.as_deref(),
                        &format!("voice: {DISK_AWAY}: the recordings that ended wait for it"),
                    );
                }
                Err(db_err("not written yet: no answer in time"))
            }
        }
    }

    /// Transmissions' numbers go on after `id` at least: a file of that number is there.
    pub(crate) fn numbers_after(&self, id: u64) {
        self.next_transmission
            .fetch_max(id.saturating_add(1), Ordering::Relaxed);
    }

    /// The next transmission's number, for the recordings' writer: a file of the number it was
    /// given may be there.
    pub(crate) fn numbers(&self) -> Arc<AtomicU64> {
        self.next_transmission.clone()
    }
}

/// What the crate's tests do to a store.
#[cfg(test)]
impl Store {
    /// Every write of the writer fails from now on, or works again.
    pub(crate) fn refuse_writes(&self, on: bool) {
        self.shared.refuse.store(on, Ordering::SeqCst);
    }

    /// The `nth` write of a handset's or a person's record from now fails (1: the next),
    /// that one alone.
    pub(crate) fn fail_record(&self, nth: u32) {
        self.fail_record.store(nth, Ordering::SeqCst);
    }

    /// `v` in place of the settings' record.
    pub(crate) fn damage_settings(&self, v: &[u8]) {
        self.kv.write(|w| w.insert(META, "settings", v)).unwrap();
    }

    /// The record [`Store::keep_damaged_settings`] kept.
    pub(crate) fn damaged_settings(&self) -> Option<Vec<u8>> {
        self.kv.read(|r| r.get(META, "settings_damaged")).unwrap()
    }
}

impl Drop for Store {
    /// What was handed in is written before the database closes.
    fn drop(&mut self) {
        // (A recordings' disk that doesn't answer holds up its own recordings alone: the rest
        // is written, and each of them is listed from its note at the next start.)
        self.ended.lock_ok().take();
        let ended = self.ended_thread.lock_ok().take();
        if ended.is_some_and(|t| !idn_common::worker::join_within(t, self.flush_wait)) {
            let (tx, rx) = mpsc::sync_channel(1);
            self.hand(Job::Flush(tx));
            let _ = rx.recv_timeout(self.flush_wait);
            return;
        }
        self.writer.lock_ok().take();
        idn_common::worker::join_taken(&self.thread);
    }
}

#[cfg(test)]
mod tests;
