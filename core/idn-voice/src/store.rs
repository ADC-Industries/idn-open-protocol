//! What Voice keeps (§V.1): channels, the site's settings, messages, the recordings' index
//! and users' settings, in one store (idn-store.md): the `voice.redb` file in the Site
//! Manager's `voice/` folder, or one the host program gives it (a schema of its Postgres);
//! the recordings themselves are files in that folder (`record.rs`).

use crate::model::{Channel, Handset, Person, Settings, UserSettings};
use crate::transcripts::Transcript;
use ended::Ended;
pub use idn_common::listened::{Listened, ListenedPage, ListenedPick};
use idn_common::sync::LockOk as _;
use idn_store::Table;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use writer::{DISK_AWAY, ENTRY_SIZE, Entry, Job, Recorded, Shared};

mod ended;
mod writer;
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

impl ClipAt {
    /// Its mark's value in [`CLIP_DELETES`].
    fn mark(&self) -> io::Result<Vec<u8>> {
        match &self.place {
            Some(p) => serde_json::to_vec(p).map_err(db_err),
            None => Ok(Vec::new()),
        }
    }

    /// Its mark's key: the object's, with the place after it (two places may hold an object
    /// of the same key, each to be removed). A key has no line break ([`crate::clips::safe_part`]).
    fn mark_key(&self) -> String {
        match &self.place {
            Some(p) => format!("{}\n{}\n{}", self.key, p.location, p.folder),
            None => self.key.clone(),
        }
    }
}

/// `at` marked to be removed.
fn owe_removal(w: &idn_store::Write<'_>, at: &ClipAt) -> io::Result<()> {
    w.insert(CLIP_DELETES, at.mark_key().as_str(), at.mark()?.as_slice())
}

/// Where an upload's mark `v` says the recording was being put.
fn put_at(v: &[u8]) -> Option<ClipAt> {
    let (key, place) = serde_json::from_slice::<(String, Option<ClipPlace>)>(v).ok()?;
    Some(ClipAt { key, place })
}

/// Recording `id`, forgotten, isn't to be sent any more; what a try may have put is marked to
/// be removed. (An upload whose end the program didn't live to note stayed there for good.)
fn forget_upload(w: &idn_store::Write<'_>, id: u64) -> io::Result<()> {
    match w.remove(CLIP_UPLOADS, &id)?.and_then(|v| put_at(&v)) {
        Some(at) => owe_removal(w, &at),
        None => Ok(()),
    }
}

/// Recording `id` forgotten: its entry, its waveform, its transcripts and its mark to be sent
/// to the bucket; its object there, if it has one, is marked to be removed. What it was, if
/// it was there (and its entry can be read). Every table that belongs to a recording is
/// cleared here, whichever way it goes. (Its file is the caller's.)
fn forget(w: &idn_store::Write<'_>, id: u64) -> io::Result<Option<Transmission>> {
    let gone = w
        .remove(TRANSMISSIONS, &id)?
        .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok());
    forget_upload(w, id)?;
    let (lo, hi) = transcripts_of_key(id);
    w.remove_range(TRANSCRIPTS, lo.as_slice()..hi.as_slice())?;
    w.remove(PEAKS, &id)?;
    if let Some(at) = gone.as_ref().and_then(Transmission::clip) {
        owe_removal(w, &at)?;
    }
    Ok(gone)
}

/// Transmission `id`'s entry changed: what it is now, or none when there is none.
fn change(
    w: &idn_store::Write<'_>,
    id: u64,
    f: impl FnOnce(&mut Transmission),
) -> io::Result<Option<Transmission>> {
    let Some(mut t) = w
        .get(TRANSMISSIONS, &id)?
        .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok())
    else {
        return Ok(None);
    };
    f(&mut t);
    let v = serde_json::to_vec(&t).map_err(db_err)?;
    w.insert(TRANSMISSIONS, &id, v.as_slice())?;
    Ok(Some(t))
}

/// `t` with its waveform: the one kept by itself, else its entry's own.
fn with_peaks(r: &idn_store::Read<'_>, t: &mut Transmission) -> io::Result<()> {
    let kept = r
        .get(PEAKS, &t.id)?
        .and_then(|v| serde_json::from_slice::<Peaks>(&v).ok());
    if kept.is_some() {
        t.peaks = kept;
    }
    Ok(())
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

impl Transmission {
    /// Who talked ([`crate::hub::Who::key`]).
    pub fn from_key(&self) -> &str {
        self.from_id.as_deref().unwrap_or(&self.from)
    }

    /// Its object, once it was sent.
    pub fn clip(&self) -> Option<ClipAt> {
        self.object.clone().map(|key| ClipAt {
            key,
            place: self.place.clone(),
        })
    }

    /// As a channel's members are given it: without its waveform (up to 200 kB each; a
    /// long list passed the 4 MiB a message may have), where it lies in the site's bucket
    /// and who protected it, which are the administrators'.
    pub fn for_members(self) -> Transmission {
        Transmission {
            peaks: None,
            object: None,
            object_bytes: None,
            place: None,
            protected_by: None,
            ..self
        }
    }

    /// [`for_members`](Self::for_members) for a guest, who is told names alone: without the
    /// lasting ids of who talked, and of whose conversation it is.
    pub fn for_guests(self) -> Transmission {
        Transmission {
            from_id: None,
            handset_id: None,
            conversation: None,
            ..self.for_members()
        }
    }
}

impl Message {
    /// As a guest is given it, who is told names alone: without the lasting ids of who sent
    /// it, and of whose conversation it is.
    pub fn for_guests(self) -> Message {
        Message {
            from_id: None,
            handset_id: None,
            conversation: None,
            ..self
        }
    }
}

/// What a removed site user's name becomes where it was who someone is, so whoever has the
/// name next isn't them.
fn former(name: &str) -> String {
    format!("{FORMER_PREFIX}{name}")
}

/// What the key of a site user who was removed starts with ([`Store::forget_user`]).
pub const FORMER_PREFIX: &str = "former:";

/// The conversation key of two users' messages.
pub fn direct(a: &str, b: &str) -> String {
    let (x, y) = if a <= b { (a, b) } else { (b, a) };
    format!("d:{x}\n{y}")
}

/// The conversation key of a channel's messages.
pub fn in_channel(id: u32) -> String {
    format!("c:{id}")
}

/// A message's key in the store: its conversation, a NUL, its sequence.
fn message_key(conv: &str, seq: u64) -> Vec<u8> {
    let mut k = conv.as_bytes().to_vec();
    k.push(0);
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

/// A transcript's key: its recording's id, then its language.
fn transcript_key(id: u64, language: &str) -> Vec<u8> {
    let mut k = id.to_be_bytes().to_vec();
    k.extend_from_slice(language.as_bytes());
    k
}

/// The keys of every transcript of recording `id`: from its id to the next one's.
fn transcripts_of_key(id: u64) -> ([u8; 8], [u8; 8]) {
    (id.to_be_bytes(), id.saturating_add(1).to_be_bytes())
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
    /// what has them.
    next_message: AtomicU64,
    next_transmission: AtomicU64,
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
            next_transmission: AtomicU64::new(next_transmission),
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

    // ---- channels

    pub fn channels(&self) -> io::Result<Vec<Channel>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(CHANNELS, .., false, |_, v| {
                if let Ok(c) = serde_json::from_slice::<Channel>(&v) {
                    out.push(c);
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|c| c.name.to_lowercase());
        Ok(out)
    }

    /// Stores a channel; `id` 0 gives it a new number. Returns it as stored.
    pub fn put_channel(&self, mut c: Channel) -> io::Result<Channel> {
        self.kv.write(|w| {
            if c.id == 0 {
                let n = meta_u64(w.get(META, "next_channel")?).max(1);
                c.id = n as u32;
                w.insert(META, "next_channel", (n + 1).to_le_bytes().as_slice())?;
            }
            w.insert(
                CHANNELS,
                &c.id,
                serde_json::to_vec(&c).map_err(db_err)?.as_slice(),
            )
        })?;
        Ok(c)
    }

    pub fn remove_channel(&self, id: u32) -> io::Result<bool> {
        self.kv.write(|w| Ok(w.remove(CHANNELS, &id)?.is_some()))
    }

    // ---- settings

    /// The site's settings: the defaults when none were ever saved; `Err` when they can't
    /// be read (`InvalidData`: the record is damaged).
    pub fn settings(&self) -> io::Result<Settings> {
        match self.kv.read(|r| r.get(META, "settings"))? {
            None => Ok(Settings::default()),
            Some(v) => serde_json::from_slice(&v).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("the settings' record is damaged: {e}"),
                )
            }),
        }
    }

    /// Keeps the settings' record as it is now beside it (`settings_damaged`), before a
    /// save takes its place: one that can't be read may be mended by hand.
    pub fn keep_damaged_settings(&self) -> io::Result<()> {
        self.kv.write(|w| match w.get(META, "settings")? {
            Some(v) => w.insert(META, "settings_damaged", v.as_slice()),
            None => Ok(()),
        })
    }

    pub fn put_settings(&self, s: &Settings) -> io::Result<()> {
        let v = serde_json::to_vec(s).map_err(db_err)?;
        self.kv.write(|w| w.insert(META, "settings", v.as_slice()))
    }

    /// A person's settings, for showing or following them: the defaults when they can't be
    /// read. Never to be written back changed ([`try_user_settings`](Self::try_user_settings)).
    pub fn user_settings(&self, name: &str) -> UserSettings {
        self.try_user_settings(name).unwrap_or_default()
    }

    /// A person's settings: the defaults when none were ever saved; `Err` when they can't be
    /// read (`InvalidData`: the record is damaged).
    pub fn try_user_settings(&self, name: &str) -> io::Result<UserSettings> {
        match self.kv.read(|r| r.get(USERS, name))? {
            None => Ok(UserSettings::default()),
            Some(v) => serde_json::from_slice(&v).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a person's settings are damaged: {e}"),
                )
            }),
        }
    }

    /// `name`'s settings made unreadable, as when the store fails.
    #[cfg(test)]
    pub(crate) fn damage_user_settings(&self, name: &str) {
        self.kv
            .write(|w| w.insert(USERS, name, b"{".as_slice()))
            .unwrap();
    }

    pub fn put_user_settings(&self, name: &str, s: &UserSettings) -> io::Result<()> {
        let v = serde_json::to_vec(s).map_err(db_err)?;
        self.kv.write(|w| w.insert(USERS, name, v.as_slice()))
    }

    /// Site user `name` was removed: their direct messages and settings go, and what was
    /// said to, by or with them is a former user's ([`FORMER_PREFIX`]; the name shown
    /// stays). (Whoever was given the name next had all of it.) In small writes, as the
    /// clean-up's.
    pub fn forget_user(&self, name: &str) -> io::Result<()> {
        self.flush()?;
        let mut mine: Vec<Vec<u8>> = Vec::new();
        let mut said: Vec<Vec<u8>> = Vec::new();
        let mut talks: Vec<u64> = Vec::new();
        let is = |k: Option<&str>| k == Some(name);
        self.kv.read(|r| {
            r.scan(MESSAGES, .., false, |k, v| {
                if let Ok(m) = serde_json::from_slice::<Message>(&v) {
                    let pair = m.conv.strip_prefix("d:").and_then(|p| p.split_once('\n'));
                    if pair.is_some_and(|(a, b)| a == name || b == name) {
                        mine.push(k);
                    } else if is(m.conversation.as_deref()) {
                        said.push(k);
                    }
                }
                Ok(true)
            })?;
            r.scan(TRANSMISSIONS, .., false, |k, v| {
                if serde_json::from_slice::<Transmission>(&v).is_ok_and(|t| {
                    t.from_key() == name
                        || is(t.conversation.as_deref())
                        || t.to.iter().any(|x| x == name)
                }) {
                    talks.push(k);
                }
                Ok(true)
            })
        })?;
        for batch in mine.chunks(PRUNE_BATCH) {
            self.kv.write(|w| {
                for k in batch {
                    w.remove(MESSAGES, k.as_slice())?;
                }
                Ok(())
            })?;
        }
        for batch in said.chunks(PRUNE_BATCH) {
            self.kv.write(|w| {
                for k in batch {
                    let Some(mut m) = w
                        .get(MESSAGES, k.as_slice())?
                        .and_then(|v| serde_json::from_slice::<Message>(&v).ok())
                    else {
                        continue;
                    };
                    m.conversation = Some(former(name));
                    let v = serde_json::to_vec(&m).map_err(db_err)?;
                    w.insert(MESSAGES, k.as_slice(), v.as_slice())?;
                }
                Ok(())
            })?;
        }
        for batch in talks.chunks(PRUNE_BATCH) {
            self.kv.write(|w| {
                for id in batch {
                    change(w, *id, |t| {
                        if t.from_key() == name {
                            t.from_id = Some(former(name));
                        }
                        if t.conversation.as_deref() == Some(name) {
                            t.conversation = Some(former(name));
                        }
                        for x in t.to.iter_mut().filter(|x| x.as_str() == name) {
                            *x = former(name);
                        }
                    })?;
                }
                Ok(())
            })?;
        }
        self.kv.write(|w| w.remove(USERS, name).map(|_| ()))
    }

    // ---- handsets (§V.13)

    pub fn handsets(&self) -> io::Result<Vec<Handset>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(HANDSETS, .., false, |_, v| {
                if let Ok(h) = serde_json::from_slice::<Handset>(&v) {
                    out.push(h);
                }
                Ok(true)
            })
        })?;
        Ok(out)
    }

    pub fn put_handset(&self, h: &Handset) -> io::Result<()> {
        self.put_handsets([h])
    }

    /// These records in one write: all of them kept, or none.
    pub fn put_handsets<'a>(&self, list: impl IntoIterator<Item = &'a Handset>) -> io::Result<()> {
        self.kv.write(|w| {
            for h in list {
                let v = serde_json::to_vec(h).map_err(db_err)?;
                self.record_ok()?;
                w.insert(HANDSETS, h.id.as_str(), v.as_slice())?;
            }
            Ok(())
        })
    }

    pub fn remove_handset(&self, id: &str) -> io::Result<()> {
        self.kv.write(|w| {
            self.record_ok()?;
            w.remove(HANDSETS, id).map(|_| ())
        })
    }

    /// Whether a record's write may go on: always, but in this crate's tests
    /// (`fail_record`).
    fn record_ok(&self) -> io::Result<()> {
        #[cfg(test)]
        {
            let left = &self.fail_record;
            let was = left.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
            if was == Ok(1) {
                return Err(db_err("the disk is full"));
            }
        }
        Ok(())
    }

    // ---- people the site's program signed in (§V.13)

    pub fn people(&self) -> io::Result<Vec<Person>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(PEOPLE, .., false, |_, v| {
                if let Ok(p) = serde_json::from_slice::<Person>(&v) {
                    out.push(p);
                }
                Ok(true)
            })
        })?;
        Ok(out)
    }

    pub fn put_person(&self, p: &Person) -> io::Result<()> {
        let v = serde_json::to_vec(p).map_err(db_err)?;
        self.kv.write(|w| {
            self.record_ok()?;
            w.insert(PEOPLE, p.assigned.id.as_str(), v.as_slice())
        })
    }

    pub fn remove_person(&self, id: &str) -> io::Result<()> {
        self.kv.write(|w| {
            self.record_ok()?;
            w.remove(PEOPLE, id).map(|_| ())
        })
    }

    // ---- messages

    /// A message, numbered at once and written down by the writer. `Err` when more waits
    /// for the store than is kept ([`WriteSettings::waiting_max`]).
    pub fn add_message(
        &self,
        conv: &str,
        from: &str,
        text: &str,
        time_ms: i64,
    ) -> io::Result<Message> {
        self.add_message_by(
            conv,
            &Sender {
                from,
                ..Default::default()
            },
            text,
            time_ms,
        )
    }

    /// [`add_message`](Self::add_message) from a handset ([`Sender`], §V.13).
    pub fn add_message_by(
        &self,
        conv: &str,
        by: &Sender<'_>,
        text: &str,
        time_ms: i64,
    ) -> io::Result<Message> {
        let Sender {
            from,
            from_id,
            handset,
            handset_id,
            conversation,
        } = *by;
        let mut m = Message {
            seq: 0,
            conv: conv.to_owned(),
            from: from.to_owned(),
            text: text.to_owned(),
            time_ms,
            handset: handset.map(str::to_owned),
            from_id: from_id.map(str::to_owned),
            handset_id: handset_id.map(str::to_owned),
            conversation: conversation.map(|c| c.key.clone()),
            conversation_name: conversation.map(|c| c.name.clone()),
        };
        let entry = Entry::Message(m.clone());
        let size = entry.size();
        if !self.shared.room(size, self.waiting_max) {
            return Err(db_err(
                "messages can't be kept now (the store takes no writes): try again later",
            ));
        }
        m.seq = self.next_message.fetch_add(1, Ordering::Relaxed);
        if !self.hand(Job::Entry(Entry::Message(m.clone()), size)) {
            return Err(db_err("the store is closing"));
        }
        Ok(m)
    }

    /// A conversation's last `n` messages, oldest first.
    pub fn history(&self, conv: &str, n: usize) -> io::Result<Vec<Message>> {
        let _ = self.flush();
        let mut lo = conv.as_bytes().to_vec();
        lo.push(0);
        let mut hi = conv.as_bytes().to_vec();
        hi.push(1);
        let rows = self
            .kv
            .read(|r| r.range_rev(MESSAGES, lo.as_slice()..hi.as_slice(), n))?;
        let mut out: Vec<Message> = rows
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect();
        out.reverse();
        Ok(out)
    }

    /// A conversation's last `n` messages that match `keep`, oldest first.
    pub fn history_where(
        &self,
        conv: &str,
        n: usize,
        keep: impl Fn(&Message) -> bool,
    ) -> io::Result<Vec<Message>> {
        let _ = self.flush();
        let mut lo = conv.as_bytes().to_vec();
        lo.push(0);
        let mut hi = conv.as_bytes().to_vec();
        hi.push(1);
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(MESSAGES, lo.as_slice()..hi.as_slice(), true, |_, v| {
                if let Ok(m) = serde_json::from_slice::<Message>(&v)
                    && keep(&m)
                {
                    out.push(m);
                }
                Ok(out.len() < n)
            })
        })?;
        out.reverse();
        Ok(out)
    }

    // ---- transmissions

    /// A transmission's number, given at once (written down with it).
    pub fn next_transmission(&self) -> io::Result<u64> {
        Ok(self.next_transmission.fetch_add(1, Ordering::Relaxed))
    }

    /// A transmission, written down by the writer.
    pub fn put_transmission(&self, t: &Transmission) -> io::Result<()> {
        let entry = Entry::Transmission(Box::new(t.clone()));
        let size = entry.size();
        if !self.room_kept(size, "a recording's entry") {
            return Err(db_err("too much waits for the store"));
        }
        self.hand(Job::Entry(entry, size));
        Ok(())
    }

    /// A transmission whose recording is still being written: `wait` runs on a thread of its
    /// own (never under the hub's lock, nor on the store's writer), waits for the file and
    /// gives the transmission to keep, or none (its file couldn't be made). What reads
    /// transmissions waits for it as for every write handed in before, so a recording is
    /// listed only once its file is.
    pub fn put_transmission_when_recorded(
        &self,
        wait: impl FnOnce() -> Option<Transmission> + Send + 'static,
    ) {
        // (With no room its file is waited for all the same, and left without an entry.)
        let size = self
            .room_kept(ENTRY_SIZE, "a recording's entry")
            .then_some(ENTRY_SIZE);
        if let Some(ended) = self.ended.lock_ok().as_ref() {
            self.shared.file_ends();
            let _ = ended.send(Ended::Recorded(Box::new(wait), size));
        }
    }

    /// Transmission `id`; `Err` too when there is none written while entries still wait to
    /// be (it may be one of them).
    pub fn transmission(&self, id: u64) -> io::Result<Option<Transmission>> {
        let written = self.flush();
        match self.kv.read(|r| r.get(TRANSMISSIONS, &id))? {
            Some(v) => Ok(serde_json::from_slice(&v).ok()),
            None => written.map(|()| None),
        }
    }

    /// [`transmission`](Self::transmission), with its waveform if it has one.
    pub fn transmission_with_peaks(&self, id: u64) -> io::Result<Option<Transmission>> {
        let Some(mut t) = self.transmission(id)? else {
            return Ok(None);
        };
        self.kv.read(|r| with_peaks(r, &mut t))?;
        Ok(Some(t))
    }

    /// Every transmission's number, and whether its sound is in the site's bucket: read in
    /// one scan, for the files on disk to be held against. (An entry that can't be read
    /// counts, as one whose sound is on disk.) [`sounds_here`](Self::sounds_here) knows
    /// from now on.
    pub(crate) fn transmission_ids(&self) -> io::Result<BTreeMap<u64, bool>> {
        // (Held over the scan: what changes meanwhile is noted after it.)
        let mut here = self.here.0.lock_ok();
        let mut out = BTreeMap::new();
        self.kv.read(|r| {
            r.scan(TRANSMISSIONS, .., false, |id, v| {
                let sent =
                    serde_json::from_slice::<Transmission>(&v).is_ok_and(|t| t.object.is_some());
                out.insert(id, sent);
                Ok(true)
            })
        })?;
        let on_disk = out.iter().filter(|(_, sent)| !**sent);
        *here = Some(on_disk.map(|(id, _)| *id).collect());
        Ok(out)
    }

    /// The recordings whose sound is a file on this machine.
    pub fn sounds_here(&self) -> SoundsHere {
        self.here.clone()
    }

    /// No recording has a file on this machine at the start: nothing to read the entries for.
    pub(crate) fn no_sounds_here(&self) {
        *self.here.0.lock_ok() = Some(BTreeSet::new());
    }

    /// Transmissions that started at or after `since_ms` and match `keep`, oldest first, at
    /// most `n` (the newest).
    pub fn transmissions_since(
        &self,
        since_ms: i64,
        n: usize,
        keep: impl Fn(&Transmission) -> bool,
    ) -> io::Result<Vec<Transmission>> {
        let pick = Pick {
            since_ms,
            limit: n,
            ..Pick::default()
        };
        self.transmissions(&pick, keep)
    }

    /// The transmissions `pick` names that match `keep`: the newest [`Pick::limit`], in
    /// the order it asks. `keep` is asked in the scan, newest first, which stops at the
    /// limit or at one older than [`Pick::since_ms`] (ids grow with time).
    pub fn transmissions(
        &self,
        pick: &Pick,
        keep: impl Fn(&Transmission) -> bool,
    ) -> io::Result<Vec<Transmission>> {
        self.picked(pick, keep, false)
    }

    /// [`transmissions`](Self::transmissions), each with its waveform if it has one.
    pub fn transmissions_with_peaks(
        &self,
        pick: &Pick,
        keep: impl Fn(&Transmission) -> bool,
    ) -> io::Result<Vec<Transmission>> {
        self.picked(pick, keep, true)
    }

    fn picked(
        &self,
        pick: &Pick,
        keep: impl Fn(&Transmission) -> bool,
        peaks: bool,
    ) -> io::Result<Vec<Transmission>> {
        use std::ops::Bound;
        let _ = self.flush();
        let mut out = Vec::new();
        let below = pick
            .before_id
            .as_ref()
            .map_or(Bound::Unbounded, Bound::Excluded);
        self.kv.read(|r| {
            let mut looked = 0;
            r.scan(TRANSMISSIONS, (Bound::Unbounded, below), true, |_, v| {
                if looked >= pick.look_at {
                    return Ok(false);
                }
                looked += 1;
                let Ok(x) = serde_json::from_slice::<Transmission>(&v) else {
                    return Ok(true);
                };
                if x.start_ms < pick.since_ms {
                    return Ok(false);
                }
                if pick.until_ms.is_some_and(|u| x.start_ms >= u) || !keep(&x) {
                    return Ok(true);
                }
                out.push(x);
                Ok(out.len() < pick.limit)
            })?;
            // (In the same read, for those given only.)
            if peaks {
                for t in &mut out {
                    with_peaks(r, t)?;
                }
            }
            Ok(())
        })?;
        if !pick.newest_first {
            out.reverse();
        }
        Ok(out)
    }

    /// Forgets transmission `id`: what it was, if it was there. Its mark to be sent to the
    /// bucket, its waveform and its transcripts go with it, and its object there, if it has
    /// one, is marked to be removed ([`Store::clip_deletes`]), in the same write.
    pub fn remove_transmission(&self, id: u64) -> io::Result<Option<Transmission>> {
        self.flush()?;
        let gone = self.kv.write(|w| forget(w, id))?;
        self.here.forget([id]);
        Ok(gone)
    }

    /// Forgets transmission `id` as [`remove_transmission`](Self::remove_transmission)
    /// does, unless it is protected.
    pub fn remove_unprotected(&self, id: u64) -> io::Result<Removal> {
        self.flush()?;
        let done = self.kv.write(|w| {
            let Some(t) = w
                .get(TRANSMISSIONS, &id)?
                .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok())
            else {
                return Ok(Removal::Missing);
            };
            if t.protected {
                return Ok(Removal::Protected);
            }
            forget(w, id)?;
            Ok(Removal::Gone(Box::new(t)))
        })?;
        if matches!(done, Removal::Gone(_)) {
            self.here.forget([id]);
        }
        Ok(done)
    }

    /// Changes transmission `id`'s entry in one write: what it is now, or none when there
    /// is none.
    fn change_transmission(
        &self,
        id: u64,
        f: impl FnOnce(&mut Transmission),
    ) -> io::Result<Option<Transmission>> {
        self.flush()?;
        self.kv.write(|w| change(w, id, f))
    }

    /// Transmission `id`'s waveform and loudness, worked out: the loudness kept in its entry,
    /// the waveform by itself, in one write (`false` when the entry is gone: nothing is kept
    /// then).
    pub fn set_analysis(
        &self,
        id: u64,
        peaks: Option<Peaks>,
        loudness_db: Option<f32>,
    ) -> io::Result<bool> {
        self.flush()?;
        self.kv.write(|w| {
            let noted = change(w, id, |t| {
                // (One the entry carried from before is out of date now.)
                t.peaks = None;
                t.loudness_db = loudness_db;
                t.analysed = true;
            })?;
            if noted.is_none() {
                return Ok(false);
            }
            match &peaks {
                Some(p) => {
                    let v = serde_json::to_vec(p).map_err(db_err)?;
                    w.insert(PEAKS, &id, v.as_slice())?;
                }
                None => {
                    w.remove(PEAKS, &id)?;
                }
            }
            Ok(true)
        })
    }

    /// Protects transmission `id` (`by` who, at what ms) or (none) unprotects it: its
    /// entry as it is now, or none when there is none.
    pub fn set_protected(
        &self,
        id: u64,
        by: Option<(&str, i64)>,
    ) -> io::Result<Option<Transmission>> {
        self.change_transmission(id, |t| match by {
            Some((who, ms)) => {
                t.protected = true;
                t.protected_by = Some(who.to_owned());
                t.protected_ms = Some(ms);
            }
            None => {
                t.protected = false;
                t.protected_by = None;
                t.protected_ms = None;
            }
        })
    }

    /// Forgets messages, transmissions (with all that is theirs), SOS records and notes older
    /// than `before_ms` (protected transmissions stay): the transmissions' ids and their objects
    /// (their files are the caller's to delete; their objects are marked to be
    /// removed, [`Store::clip_deletes`], in the same write). An error part-way leaves what
    /// went before it gone: [`Store::prune_batches`] tells each as it goes.
    pub fn prune(&self, before_ms: i64) -> io::Result<Vec<(u64, Option<ClipAt>)>> {
        let mut all = Vec::new();
        self.prune_batches(before_ms, |gone| {
            all.extend(gone);
            true
        })?;
        Ok(all)
    }

    /// [`prune`](Self::prune), [`PRUNE_BATCH`] records a write, so what else is written
    /// waits for one of them alone. `each` is told the transmissions gone after each write
    /// of theirs (and none, before each of the other records'), and says whether to go on;
    /// what is left when it says no is the next call's.
    pub(crate) fn prune_batches(
        &self,
        before_ms: i64,
        mut each: impl FnMut(Vec<(u64, Option<ClipAt>)>) -> bool,
    ) -> io::Result<()> {
        self.flush()?;
        // (A record that doesn't read as a transmission is kept: it names no file.)
        let old = |v: &[u8]| {
            serde_json::from_slice::<Transmission>(v)
                .is_ok_and(|x| x.end_ms < before_ms && !x.protected)
        };
        for batch in self.keys_of(TRANSMISSIONS, old)?.chunks(PRUNE_BATCH) {
            let gone = self.kv.write(|w| {
                let mut gone = Vec::with_capacity(batch.len());
                for &id in batch {
                    // (Protected, or removed, since it was looked up.)
                    if w.get(TRANSMISSIONS, &id)?.is_some_and(|v| old(&v)) {
                        gone.push((id, forget(w, id)?.and_then(|t| t.clip())));
                    }
                }
                Ok(gone)
            })?;
            self.here.forget(gone.iter().map(|(id, _)| *id));
            if !each(gone) {
                return Ok(());
            }
        }
        let mut go = || each(Vec::new());
        let message =
            |v: &[u8]| serde_json::from_slice::<Message>(v).map_or(true, |x| x.time_ms < before_ms);
        let sos = |v: &[u8]| {
            serde_json::from_slice::<SosRecord>(v).map_or(true, |x| {
                x.ack_ms.unwrap_or(x.time_ms).max(x.time_ms) < before_ms
            })
        };
        let note = |v: &[u8]| {
            serde_json::from_slice::<Note>(v).map_or(true, |x| {
                x.end_ms.unwrap_or(x.at_ms).max(x.at_ms) < before_ms
            })
        };
        self.prune_table(MESSAGES, message, &mut go)?;
        self.prune_table(SOS_LOG, sos, &mut go)?;
        self.prune_table(NOTES, note, &mut go)?;
        Ok(())
    }

    /// The keys of `t`'s records that `old` says yes to. (A read: no write waits for it.)
    fn keys_of<K: idn_store::KeyCodec + ?Sized>(
        &self,
        t: Table<K, [u8]>,
        old: impl Fn(&[u8]) -> bool,
    ) -> io::Result<Vec<K::Owned>> {
        let mut keys = Vec::new();
        self.kv.read(|r| {
            r.scan(t, .., false, |k, v| {
                if old(&v) {
                    keys.push(k);
                }
                Ok(true)
            })
        })?;
        Ok(keys)
    }

    /// Removes `t`'s records that `old` says yes to, [`PRUNE_BATCH`] a write, while `go`
    /// (asked before each) says so; how many went.
    fn prune_table<K: idn_store::KeyCodec + ?Sized>(
        &self,
        t: Table<K, [u8]>,
        old: impl Fn(&[u8]) -> bool,
        go: &mut dyn FnMut() -> bool,
    ) -> io::Result<u64> {
        let mut n = 0;
        for batch in self.keys_of(t, &old)?.chunks(PRUNE_BATCH) {
            if !go() {
                break;
            }
            n += self.kv.write(|w| {
                let mut n = 0u64;
                for k in batch {
                    let k = <K::Owned as std::borrow::Borrow<K>>::borrow(k);
                    // (Written again since it was looked up: an SOS pressed again.)
                    if w.get(t, k)?.is_some_and(|v| old(&v)) {
                        w.remove(t, k)?;
                        n += 1;
                    }
                }
                Ok(n)
            })?;
        }
        Ok(n)
    }

    /// Messages sent from `since_ms` until before `until_ms`, oldest first: a channel's
    /// only, or every conversation's.
    pub fn messages_between(
        &self,
        since_ms: i64,
        until_ms: i64,
        channel: Option<u32>,
    ) -> io::Result<Vec<Message>> {
        let _ = self.flush();
        let (lo, hi) = match channel {
            Some(c) => {
                let conv = in_channel(c);
                let mut lo = conv.as_bytes().to_vec();
                lo.push(0);
                let mut hi = conv.into_bytes();
                hi.push(1);
                (Some(lo), Some(hi))
            }
            None => (None, None),
        };
        use std::ops::Bound;
        let range = (
            lo.as_deref().map_or(Bound::Unbounded, Bound::Included),
            hi.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
        );
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(MESSAGES, range, false, |_, v| {
                if let Ok(m) = serde_json::from_slice::<Message>(&v)
                    && m.time_ms >= since_ms
                    && m.time_ms < until_ms
                {
                    out.push(m);
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|m| (m.time_ms, m.seq));
        Ok(out)
    }

    // ---- who listened to what

    /// `user` listened to recording `id` (`ms` of it, when said) at `at_ms`: numbered and
    /// written at once.
    pub fn add_listened(
        &self,
        id: u64,
        user: &str,
        at_ms: i64,
        ms: Option<u64>,
    ) -> io::Result<Listened> {
        self.kv.write(|w| {
            let seq = meta_u64(w.get(META, "next_listened")?).max(1);
            let l = Listened {
                seq,
                at: at_ms.max(0) as u64 / 1000,
                id: id.to_string(),
                user: user.to_owned(),
                machine: String::new(),
                how: idn_common::listened::PLAY.to_owned(),
                ms,
            };
            let v = serde_json::to_vec(&l).map_err(db_err)?;
            w.insert(LISTENED, &seq, v.as_slice())?;
            w.insert(META, "next_listened", (seq + 1).to_le_bytes().as_slice())?;
            Ok(l)
        })
    }

    /// The page of listens `pick` asks for, oldest first (numbers grow with time).
    pub fn listened(&self, pick: &ListenedPick) -> io::Result<ListenedPage> {
        use std::ops::Bound;
        let read = |v: &[u8]| serde_json::from_slice::<Listened>(v).ok();
        let mut page = ListenedPage::new(true);
        self.kv.read(|r| {
            let mut after = pick.after;
            if after == 0 && pick.from > 0 {
                // (Looked for from the newest back: a read of the last days doesn't go
                // through the years before them. A later page starts past them anyway.)
                r.scan(LISTENED, .., true, |seq, v| {
                    let older = read(&v).is_some_and(|l| l.at < pick.from);
                    if older {
                        after = seq;
                    }
                    Ok(!older)
                })?;
            }
            let above = (Bound::Excluded(&after), Bound::Unbounded);
            r.scan(LISTENED, above, false, |_, v| {
                Ok(read(&v).is_none_or(|l| page.take(pick, l)))
            })
        })?;
        Ok(page)
    }

    /// Forgets listens before `before_ms`; how many went.
    pub fn prune_listened(&self, before_ms: i64) -> io::Result<u64> {
        self.prune_listened_while(before_ms, &mut || true)
    }

    /// [`prune_listened`](Self::prune_listened) in small writes, while `go` (asked before
    /// each) says so.
    pub(crate) fn prune_listened_while(
        &self,
        before_ms: i64,
        go: &mut dyn FnMut() -> bool,
    ) -> io::Result<u64> {
        let before = before_ms.max(0) as u64;
        let old = |v: &[u8]| {
            serde_json::from_slice::<Listened>(v)
                .map_or(true, |x| x.at.saturating_mul(1000) < before)
        };
        self.prune_table(LISTENED, old, go)
    }

    // ---- the SOS log

    /// A number for a new SOS record, given at once.
    pub fn next_sos(&self) -> u64 {
        self.next_sos.fetch_add(1, Ordering::Relaxed)
    }

    /// An SOS record as it is now (raised, pressed again, acknowledged): written down by
    /// the writer, never waited for.
    pub fn put_sos(&self, r: &SosRecord) {
        let entry = Entry::Sos(Box::new(r.clone()));
        let size = entry.size();
        if self.room_kept(size, "an SOS record") {
            self.hand(Job::Entry(entry, size));
        }
    }

    /// The SOS alerts nobody acknowledged whose last press is at `since_ms` or after, by
    /// first press, and the highest alert number in the log.
    pub fn open_sos(&self, since_ms: i64) -> io::Result<(Vec<SosRecord>, u64)> {
        let (mut out, mut highest) = (Vec::new(), 0);
        self.kv.read(|r| {
            r.scan(SOS_LOG, .., false, |_, v| {
                if let Ok(x) = serde_json::from_slice::<SosRecord>(&v) {
                    highest = highest.max(x.alert);
                    if x.ack_ms.is_none() && x.time_ms >= since_ms {
                        out.push(x);
                    }
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|x| (x.first_ms, x.key));
        Ok((out, highest))
    }

    /// The SOS records open at some time from `since_ms` until before `until_ms` (from
    /// their first press to their acknowledgement, or their last press while open), by
    /// first press.
    pub fn sos_records(&self, since_ms: i64, until_ms: i64) -> io::Result<Vec<SosRecord>> {
        let _ = self.flush();
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(SOS_LOG, .., false, |_, v| {
                if let Ok(x) = serde_json::from_slice::<SosRecord>(&v) {
                    let end = x.ack_ms.unwrap_or(x.time_ms).max(x.first_ms);
                    if x.first_ms < until_ms && end >= since_ms {
                        out.push(x);
                    }
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|x| (x.first_ms, x.key));
        Ok(out)
    }

    // ---- notes on the timeline

    /// A note, numbered and written at once (its `id` is set here).
    pub fn add_note(&self, mut n: Note) -> io::Result<Note> {
        self.kv.write(|w| {
            let id = meta_u64(w.get(META, "next_note")?).max(1);
            n.id = id;
            let v = serde_json::to_vec(&n).map_err(db_err)?;
            w.insert(NOTES, &id, v.as_slice())?;
            w.insert(META, "next_note", (id + 1).to_le_bytes().as_slice())?;
            Ok(n)
        })
    }

    /// Forgets note `id`: whether it was there.
    pub fn remove_note(&self, id: u64) -> io::Result<bool> {
        self.kv.write(|w| w.remove(NOTES, &id).map(|v| v.is_some()))
    }

    /// The notes from `since_ms` until before `until_ms` (any part of them), by time.
    pub fn notes(&self, since_ms: i64, until_ms: i64) -> io::Result<Vec<Note>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(NOTES, .., false, |_, v| {
                if let Ok(x) = serde_json::from_slice::<Note>(&v) {
                    let end = x.end_ms.unwrap_or(x.at_ms).max(x.at_ms);
                    if x.at_ms < until_ms && end >= since_ms {
                        out.push(x);
                    }
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|x| (x.at_ms, x.id));
        Ok(out)
    }

    // ---- transcripts (§V.7)

    /// Keeps `t` as recording `id`'s transcript in its language (replacing one there was),
    /// its language listed in the recording's entry, in one write. `false` when the
    /// recording is gone (removed while its transcript was made): nothing is kept then.
    pub fn put_transcript(&self, id: u64, t: &Transcript) -> io::Result<bool> {
        self.flush()?;
        let v = serde_json::to_vec(t).map_err(db_err)?;
        self.kv.write(|w| {
            let Some(mut x) = w
                .get(TRANSMISSIONS, &id)?
                .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok())
            else {
                return Ok(false);
            };
            w.insert(
                TRANSCRIPTS,
                transcript_key(id, &t.language).as_slice(),
                v.as_slice(),
            )?;
            if !x.transcripts.contains(&t.language) {
                x.transcripts.push(t.language.clone());
                x.transcripts.sort();
                let e = serde_json::to_vec(&x).map_err(db_err)?;
                w.insert(TRANSMISSIONS, &id, e.as_slice())?;
            }
            Ok(true)
        })
    }

    /// Recording `id`'s transcript in `language`, if one is kept.
    pub fn transcript(&self, id: u64, language: &str) -> io::Result<Option<Transcript>> {
        Ok(self
            .kv
            .read(|r| r.get(TRANSCRIPTS, transcript_key(id, language).as_slice()))?
            .and_then(|v| serde_json::from_slice(&v).ok()))
    }

    /// Every transcript kept of recording `id`, by language.
    pub fn transcripts_of(&self, id: u64) -> io::Result<Vec<Transcript>> {
        let (lo, hi) = transcripts_of_key(id);
        let rows = self
            .kv
            .read(|r| r.range(TRANSCRIPTS, lo.as_slice()..hi.as_slice(), usize::MAX))?;
        Ok(rows
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect())
    }

    /// Forgets recording `id`'s transcript in `language`, or (none) all of them, and takes
    /// them off its entry, in one write: the languages forgotten, or none when there is no
    /// such recording.
    pub fn remove_transcripts(
        &self,
        id: u64,
        language: Option<&str>,
    ) -> io::Result<Option<Vec<String>>> {
        self.flush()?;
        self.kv.write(|w| {
            let Some(mut x) = w
                .get(TRANSMISSIONS, &id)?
                .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok())
            else {
                return Ok(None);
            };
            let (lo, hi) = transcripts_of_key(id);
            let mut gone = Vec::new();
            for (k, _) in w.range(TRANSCRIPTS, lo.as_slice()..hi.as_slice(), usize::MAX)? {
                let lang = String::from_utf8_lossy(k.get(8..).unwrap_or_default()).into_owned();
                if language.is_none_or(|l| l == lang) {
                    w.remove(TRANSCRIPTS, k.as_slice())?;
                    gone.push(lang);
                }
            }
            let before = x.transcripts.len();
            x.transcripts
                .retain(|l| language.is_some_and(|one| one != l));
            if x.transcripts.len() != before {
                let e = serde_json::to_vec(&x).map_err(db_err)?;
                w.insert(TRANSMISSIONS, &id, e.as_slice())?;
            }
            Ok(Some(gone))
        })
    }

    /// The transmissions `pick` names that match `keep` and have a transcript `found` takes,
    /// each with those transcripts: at most [`Pick::limit`] transmissions, newest first in
    /// the scan, in the order `pick` asks. One read: the transcripts are read only for the
    /// transmissions that have any.
    pub fn search_transcripts(
        &self,
        pick: &Pick,
        keep: impl Fn(&Transmission) -> bool,
        found: impl Fn(&Transcript) -> bool,
    ) -> io::Result<Vec<(Transmission, Vec<Transcript>)>> {
        use std::ops::Bound;
        let _ = self.flush();
        let mut out = Vec::new();
        if pick.limit == 0 {
            return Ok(out);
        }
        let below = pick
            .before_id
            .as_ref()
            .map_or(Bound::Unbounded, Bound::Excluded);
        self.kv.read(|r| {
            r.scan(TRANSMISSIONS, (Bound::Unbounded, below), true, |_, v| {
                let Ok(x) = serde_json::from_slice::<Transmission>(&v) else {
                    return Ok(true);
                };
                if x.start_ms < pick.since_ms {
                    return Ok(false);
                }
                if x.transcripts.is_empty()
                    || pick.until_ms.is_some_and(|u| x.start_ms >= u)
                    || !keep(&x)
                {
                    return Ok(true);
                }
                let (lo, hi) = transcripts_of_key(x.id);
                let hits: Vec<Transcript> = r
                    .range(TRANSCRIPTS, lo.as_slice()..hi.as_slice(), usize::MAX)?
                    .into_iter()
                    .filter_map(|(_, t)| serde_json::from_slice::<Transcript>(&t).ok())
                    .filter(|t| found(t))
                    .collect();
                if !hits.is_empty() {
                    out.push((x, hits));
                }
                Ok(out.len() < pick.limit)
            })
        })?;
        if !pick.newest_first {
            out.reverse();
        }
        Ok(out)
    }

    // ---- the site's bucket (§V.7)

    /// The recordings marked to be sent to the bucket, oldest first.
    pub fn clip_uploads(&self) -> io::Result<Vec<u64>> {
        let _ = self.flush();
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(CLIP_UPLOADS, .., false, |id, _| {
                out.push(id);
                Ok(true)
            })
        })?;
        Ok(out)
    }

    /// The objects marked to be removed, each with where it was put.
    pub fn clip_deletes(&self) -> io::Result<Vec<ClipAt>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(CLIP_DELETES, .., false, |mark, v| {
                let key = mark.split('\n').next().unwrap_or_default().to_owned();
                let place = serde_json::from_slice(&v).ok();
                out.push(ClipAt { key, place });
                Ok(true)
            })
        })?;
        Ok(out)
    }

    /// Recording `id` is about to be put at `at`: noted with its mark to be sent, so its
    /// object is known though the program ends before its entry says so. One an earlier try
    /// was putting elsewhere (another setting, its channel's name since changed) is marked to
    /// be removed, in the same write.
    pub(crate) fn clip_upload_to(&self, id: u64, at: &ClipAt) -> io::Result<PutTo> {
        self.kv.write(|w| {
            if w.get(CLIP_DELETES, at.mark_key().as_str())?.is_some() {
                return Ok(PutTo::Wait);
            }
            // (Removed meanwhile: it is no longer marked.)
            let Some(before) = w.get(CLIP_UPLOADS, &id)? else {
                return Ok(PutTo::Go);
            };
            let v = serde_json::to_vec(&(&at.key, &at.place)).map_err(db_err)?;
            w.insert(CLIP_UPLOADS, &id, v.as_slice())?;
            match put_at(&before) {
                // (One with no place noted may be `at` itself, once there is a place.)
                Some(b) if b != *at && (b.place.is_some() || at.place.is_none()) => {
                    owe_removal(w, &b)?;
                    Ok(PutTo::Moved)
                }
                _ => Ok(PutTo::Go),
            }
        })
    }

    /// Transmission `id`'s sound was put at `at` (`bytes` long): its entry says so, the
    /// place too, and its mark to be sent is taken off, in one write. `false` when the entry is
    /// gone meanwhile (removed while it was sent): the object is marked to be removed
    /// then.
    pub fn set_object(&self, id: u64, at: &ClipAt, bytes: u64) -> io::Result<bool> {
        self.flush()?;
        let noted = self.kv.write(|w| {
            w.remove(CLIP_UPLOADS, &id)?;
            let found = w
                .get(TRANSMISSIONS, &id)?
                .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok());
            let Some(mut t) = found else {
                owe_removal(w, at)?;
                return Ok(false);
            };
            t.object = Some(at.key.clone());
            t.object_bytes = Some(bytes);
            t.place = at.place.clone();
            let v = serde_json::to_vec(&t).map_err(db_err)?;
            w.insert(TRANSMISSIONS, &id, v.as_slice())?;
            Ok(true)
        })?;
        self.here.forget([id]);
        Ok(noted)
    }

    /// At most `n` recordings numbered above `after` that were sent with no place noted:
    /// their ids and keys, oldest first.
    pub(crate) fn unplaced(&self, after: u64, n: usize) -> io::Result<Vec<(u64, String)>> {
        use std::ops::Bound;
        let mut out = Vec::new();
        self.kv.read(|r| {
            let above = (Bound::Excluded(&after), Bound::Unbounded);
            r.scan(TRANSMISSIONS, above, false, |id, v| {
                if let Ok(t) = serde_json::from_slice::<Transmission>(&v)
                    && t.place.is_none()
                    && let Some(key) = t.object
                {
                    out.push((id, key));
                }
                Ok(out.len() < n)
            })
        })?;
        Ok(out)
    }

    /// The recordings `found` (their ids and keys) lie in `place`: noted in each entry that
    /// has none. How many were.
    pub(crate) fn note_place(
        &self,
        found: &[(u64, String)],
        place: &ClipPlace,
    ) -> io::Result<usize> {
        self.kv.write(|w| {
            let mut n = 0;
            for (id, key) in found {
                let entry = w
                    .get(TRANSMISSIONS, id)?
                    .and_then(|v| serde_json::from_slice::<Transmission>(&v).ok());
                let Some(mut t) =
                    entry.filter(|t| t.place.is_none() && t.object.as_ref() == Some(key))
                else {
                    continue;
                };
                t.place = Some(place.clone());
                let v = serde_json::to_vec(&t).map_err(db_err)?;
                w.insert(TRANSMISSIONS, id, v.as_slice())?;
                n += 1;
            }
            Ok(n)
        })
    }

    /// Transmission `id` needs no sending (gone, sent already, nothing to send): its mark
    /// taken off.
    pub fn clip_upload_done(&self, id: u64) -> io::Result<()> {
        self.kv.write(|w| w.remove(CLIP_UPLOADS, &id).map(|_| ()))
    }

    /// The object `at` is gone from its place (or given up on): its mark taken off.
    pub fn clip_delete_done(&self, at: &ClipAt) -> io::Result<()> {
        self.kv
            .write(|w| w.remove(CLIP_DELETES, at.mark_key().as_str()).map(|_| ()))
    }

    /// Whether the object `at` is still marked to be removed.
    pub(crate) fn clip_delete_owed(&self, at: &ClipAt) -> io::Result<bool> {
        let mark = self
            .kv
            .read(|r| r.get(CLIP_DELETES, at.mark_key().as_str()))?;
        Ok(mark.is_some())
    }

    /// The object `at`, to be removed with no place noted, was found in the place it says now:
    /// noted in its mark, before it is removed there. (With the program ended between the
    /// removal and its mark taken off, it was looked for at every start and found nowhere.)
    pub(crate) fn clip_delete_in(&self, at: &ClipAt) -> io::Result<()> {
        self.kv
            .write(|w| match w.remove(CLIP_DELETES, at.key.as_str())? {
                Some(_) => owe_removal(w, at),
                None => Ok(()),
            })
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
mod tests {
    use super::*;
    use crate::model::{Access, Kind};

    fn dir(name: &str) -> idn_common::testing::TempDir {
        idn_common::testing::TempDir::new(&format!("voice-store-{name}"))
    }

    /// Messages and transmissions written by the writer thread are there after a restart,
    /// and their numbers go on from where they were.
    #[test]
    fn numbers_go_on_after_a_restart() {
        let d = dir("restart");
        let t = |id| Transmission {
            id,
            channel: Some(1),
            to: Vec::new(),
            from: "a".into(),
            start_ms: 1,
            end_ms: 2,
            frames: 3,
            handset: None,
            from_id: None,
            object: None,
            object_bytes: None,
            ..Default::default()
        };
        {
            let s = Store::open(&d, None).unwrap();
            for i in 0..5 {
                s.add_message("c:1", "a", &format!("m{i}"), i).unwrap();
            }
            let id = s.next_transmission().unwrap();
            s.put_transmission(&t(id)).unwrap();
            assert_eq!(s.history("c:1", 10).unwrap().len(), 5);
        }
        let s = Store::open(&d, None).unwrap();
        let m = s.add_message("c:1", "a", "after", 9).unwrap();
        assert_eq!(m.seq, 6);
        assert_eq!(s.next_transmission().unwrap(), 2);
        assert!(s.transmission(1).unwrap().is_some());
        let h = s.history("c:1", 10).unwrap();
        assert_eq!(h.len(), 6);
        assert_eq!(h.last().unwrap().text, "after");
        drop(s);
    }

    #[test]
    fn channels_messages_and_transmissions_are_kept() {
        let d = dir("keep");
        let s = Store::open(&d, None).unwrap();
        let c = s
            .put_channel(Channel {
                id: 0,
                name: "Crew".into(),
                description: String::new(),
                kind: Kind::Walkie {
                    half_duplex: false,
                    limit_s: 60,
                },
                access: Access::Open,
                record: true,
                talk_source: None,
                as_source: false,
                store_forward_s: None,
                jitter_start_ms: None,
                jitter_max_ms: None,
                latency: None,
                talkback: false,
                dispatch_line: false,
                voice: true,
                messaging: true,
            })
            .unwrap();
        assert_eq!(c.id, 1);
        let c2 = s
            .put_channel(Channel {
                id: 0,
                name: "B".into(),
                ..c.clone()
            })
            .unwrap();
        assert_eq!(c2.id, 2);
        assert_eq!(s.channels().unwrap().len(), 2);
        for i in 0..5 {
            s.add_message(&in_channel(1), "ann", &format!("m{i}"), 1000 + i)
                .unwrap();
        }
        s.add_message(&direct("bob", "ann"), "bob", "hi", 2000)
            .unwrap();
        let h = s.history(&in_channel(1), 3).unwrap();
        assert_eq!(
            h.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            ["m2", "m3", "m4"]
        );
        let odd = |m: &Message| m.text.ends_with(['1', '3']);
        let h = s.history_where(&in_channel(1), 1, odd).unwrap();
        assert_eq!((h.len(), h[0].text.as_str()), (1, "m3"));
        assert_eq!(
            s.history_where(&in_channel(1), 9, odd).unwrap()[0].text,
            "m1"
        );
        assert_eq!(s.history(&direct("ann", "bob"), 10).unwrap().len(), 1);
        let id = s.next_transmission().unwrap();
        s.put_transmission(&Transmission {
            id,
            channel: Some(1),
            to: vec![],
            from: "ann".into(),
            start_ms: 5000,
            end_ms: 6000,
            frames: 50,
            handset: Some("Truck 12".into()),
            from_id: Some("driver:D1".into()),
            object: None,
            object_bytes: None,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(s.transmissions_since(4000, 10, |_| true).unwrap().len(), 1);
        assert!(
            s.transmissions_since(5001, 10, |_| true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(s.prune(7000).unwrap(), vec![(id, None)]);
        assert!(s.history(&in_channel(1), 10).unwrap().is_empty());
        drop(s);
        let s = Store::open(&d, None).unwrap();
        assert_eq!(s.channels().unwrap().len(), 2);
    }

    /// Handsets (§V.13) are kept, changed and removed; a record from before a field was
    /// added loads with its default.
    #[test]
    fn handsets_are_kept() {
        let d = dir("handsets");
        let h: Handset = serde_json::from_value(serde_json::json!({
            "id": "habc", "name": "Truck 12", "created_ms": 1
        }))
        .unwrap();
        assert!(h.driver.is_none() && !h.revoked && h.secret_sha256.is_empty());
        {
            let s = Store::open(&d, None).unwrap();
            s.put_handset(&h).unwrap();
            s.put_handset(&Handset {
                id: "hdef".into(),
                name: "Truck 7".into(),
                revoked: true,
                ..h.clone()
            })
            .unwrap();
            s.remove_handset("hdef").unwrap();
        }
        let s = Store::open(&d, None).unwrap();
        assert_eq!(s.handsets().unwrap(), vec![h]);
        drop(s);
    }

    /// Transmissions picked by time, by id (paging back), by a filter in the scan, at most
    /// a number (the newest), oldest or newest first.
    #[test]
    fn transmissions_are_picked() {
        let d = dir("pick");
        let s = Store::open(&d, None).unwrap();
        // Ids 1 to 10, started at 1000, 2000, … ; the even ones in channel 2.
        for i in 1..=10u64 {
            let id = s.next_transmission().unwrap();
            assert_eq!(id, i);
            s.put_transmission(&Transmission {
                id,
                channel: Some(if i % 2 == 0 { 2 } else { 1 }),
                to: Vec::new(),
                from: "ann".into(),
                start_ms: i as i64 * 1000,
                end_ms: i as i64 * 1000 + 500,
                frames: 1,
                handset: None,
                from_id: None,
                object: None,
                object_bytes: None,
                ..Default::default()
            })
            .unwrap();
        }
        let ids = |p: Pick, even: bool| -> Vec<u64> {
            s.transmissions(&p, |t| !even || t.channel == Some(2))
                .unwrap()
                .iter()
                .map(|t| t.id)
                .collect()
        };
        // The newest 3, oldest first (as before), or newest first.
        let three = Pick {
            limit: 3,
            ..Pick::default()
        };
        assert_eq!(ids(three.clone(), false), [8, 9, 10]);
        let newest = Pick {
            newest_first: true,
            ..three.clone()
        };
        assert_eq!(ids(newest.clone(), false), [10, 9, 8]);
        // The next page back.
        let back = Pick {
            before_id: Some(8),
            ..newest
        };
        assert_eq!(ids(back, false), [7, 6, 5]);
        // A time window: started at 3000 up to before 7000; the even ones.
        let window = Pick {
            since_ms: 3000,
            until_ms: Some(7000),
            ..Pick::default()
        };
        assert_eq!(ids(window.clone(), false), [3, 4, 5, 6]);
        assert_eq!(ids(window, true), [4, 6]);
        assert_eq!(ids(three, true), [6, 8, 10]);
        // The newest few looked at, matching or not.
        let few = Pick {
            look_at: 3,
            ..Pick::default()
        };
        assert_eq!(ids(few, true), [8, 10]);
        drop(s);
    }

    /// SOS records (raised, then acknowledged), notes, messages by range and channel, and
    /// listens: kept, read back, pruned, and numbered on after a restart.
    #[test]
    fn sos_notes_messages_and_listens_are_kept() {
        let d = dir("timeline");
        let s = Store::open(&d, None).unwrap();
        let key = s.next_sos();
        let mut r = SosRecord {
            key,
            alert: 1,
            raised: SosFrom::Handset {
                handset_id: "H1".into(),
                handset: "Truck 3".into(),
                driver: Some("D1".into()),
            },
            from: "Dan".into(),
            from_id: Some("driver:D1".into()),
            first_ms: 1000,
            time_ms: 1000,
            count: 1,
            position: None,
            text: String::new(),
            ack_ms: None,
            by: None,
        };
        s.put_sos(&r);
        r.ack_ms = Some(3000);
        r.by = Some("ann".into());
        s.put_sos(&r);
        assert_eq!(s.sos_records(0, i64::MAX).unwrap(), [r.clone()]);
        assert_eq!(s.sos_records(2500, 2600).unwrap().len(), 1);
        assert!(s.sos_records(3001, i64::MAX).unwrap().is_empty());
        let note = |at_ms| Note {
            id: 0,
            kind: "note".into(),
            at_ms,
            end_ms: None,
            text: "x".into(),
            channel: Some(1),
            by: "ann".into(),
            made_ms: 0,
        };
        let n = s.add_note(note(2000)).unwrap();
        assert_eq!(n.id, 1);
        assert_eq!(s.notes(0, 5000).unwrap(), std::slice::from_ref(&n));
        assert!(s.notes(2001, 5000).unwrap().is_empty());
        s.add_message("c:1", "ann", "hi", 1500).unwrap();
        s.add_message("c:2", "ann", "there", 1600).unwrap();
        s.add_message(&direct("ann", "bob"), "ann", "psst", 1700)
            .unwrap();
        assert_eq!(s.messages_between(0, 5000, Some(1)).unwrap().len(), 1);
        assert_eq!(s.messages_between(0, 5000, None).unwrap().len(), 3);
        assert_eq!(
            s.messages_between(1550, 1650, None).unwrap()[0].text,
            "there"
        );
        let l = s.add_listened(7, "Sam", 1000, Some(5)).unwrap();
        let l2 = s.add_listened(8, "Kim", 4000, None).unwrap();
        let all = ListenedPick {
            limit: 10,
            ..Default::default()
        };
        assert_eq!(s.listened(&all).unwrap().entries, [l.clone(), l2.clone()]);
        // By recording, by time, and a page at a time.
        let of = |id: Option<&str>, from, to| ListenedPick {
            id: id.map(str::to_owned),
            from,
            to,
            ..Default::default()
        };
        let one = s.listened(&of(Some("7"), 0, u64::MAX)).unwrap();
        assert_eq!(one.entries, std::slice::from_ref(&l));
        let late = s.listened(&of(None, 2, u64::MAX)).unwrap();
        assert_eq!(late.entries, std::slice::from_ref(&l2));
        let early = s.listened(&of(None, 0, 1)).unwrap();
        assert_eq!(early.entries, std::slice::from_ref(&l));
        assert!(s.listened(&of(None, 5, u64::MAX)).unwrap().is_empty());
        let mut paged = ListenedPick {
            limit: 1,
            ..Default::default()
        };
        let first = s.listened(&paged).unwrap();
        assert_eq!((first.entries[0].seq, first.next), (l.seq, Some(l.seq)));
        paged.after = l.seq;
        let second = s.listened(&paged).unwrap();
        assert_eq!((second.entries[0].seq, second.next), (l2.seq, None));
        // Before 2500: the SOS (acknowledged at 3000) stays, the note and messages go.
        s.prune(2500).unwrap();
        assert_eq!(s.sos_records(0, i64::MAX).unwrap().len(), 1);
        assert!(s.notes(0, i64::MAX).unwrap().is_empty());
        assert!(s.messages_between(0, i64::MAX, None).unwrap().is_empty());
        assert_eq!(s.prune_listened(2000).unwrap(), 1);
        assert_eq!(s.listened(&all).unwrap().entries, [l2]);
        assert!(s.remove_note(n.id).is_ok_and(|gone| !gone));
        drop(s);
        let s = Store::open(&d, None).unwrap();
        assert_eq!(s.next_sos(), key + 1);
        assert_eq!(s.add_note(note(1)).unwrap().id, 2);
        assert_eq!(s.add_listened(9, "Lee", 5000, None).unwrap().seq, l.seq + 2);
    }

    /// A store whose failed writes are tried again at once.
    fn quick() -> WriteSettings {
        WriteSettings {
            retry_first: std::time::Duration::from_millis(10),
            retry_max: std::time::Duration::from_millis(40),
            stop_wait: std::time::Duration::from_millis(50),
            ..WriteSettings::default()
        }
    }

    fn written(s: &Store) {
        let within = std::time::Duration::from_secs(10);
        idn_common::testing::wait_for("written", within, || s.flush().is_ok());
    }

    fn texts(s: &Store) -> Vec<String> {
        let all = s.history("c:1", 1000).unwrap();
        all.into_iter().map(|m| m.text).collect()
    }

    fn entry(id: u64) -> Transmission {
        Transmission {
            id,
            from: "ann".into(),
            start_ms: 1,
            end_ms: 2,
            frames: 3,
            ..Default::default()
        }
    }

    fn sos(key: u64) -> SosRecord {
        SosRecord {
            key,
            alert: key,
            raised: SosFrom::Handset {
                handset_id: "h1".into(),
                handset: "Truck 1".into(),
                driver: None,
            },
            from: "Dan".into(),
            from_id: None,
            first_ms: 1000,
            time_ms: 1000,
            count: 1,
            position: None,
            text: String::new(),
            ack_ms: None,
            by: None,
        }
    }

    /// An acknowledged SOS stays so, whatever open record of it comes after (a press that
    /// was overtaken by the acknowledgement): it isn't opened again at the next start.
    #[test]
    fn an_acknowledged_sos_stays_acknowledged() {
        let d = idn_common::testing::TempDir::new("voice-store-sos-ack");
        let s = Store::open(d.path(), None).unwrap();
        s.put_sos(&SosRecord {
            ack_ms: Some(2000),
            by: Some("ann".into()),
            ..sos(1)
        });
        s.put_sos(&SosRecord { count: 2, ..sos(1) });
        s.put_sos(&sos(2));
        s.flush().unwrap();
        // One of a later write too.
        s.put_sos(&SosRecord { count: 3, ..sos(1) });
        s.flush().unwrap();
        let open: Vec<u64> = s.open_sos(0).unwrap().0.iter().map(|r| r.key).collect();
        assert_eq!(open, [2]);
        let all = s.sos_records(0, i64::MAX).unwrap();
        let first = all.iter().find(|r| r.key == 1).unwrap();
        assert_eq!(first.by.as_deref(), Some("ann"));
    }

    /// An SOS record is a handset's or a person's, and reads back as what it was written.
    #[test]
    fn an_sos_record_is_a_handsets_or_a_persons() {
        let h = sos(1);
        let v = serde_json::to_value(&h).unwrap();
        assert_eq!(v["handset_id"], "h1");
        assert_eq!(v["handset"], "Truck 1");
        assert!(v.get("person_id").is_none() && v.get("raised").is_none());
        assert_eq!(serde_json::from_value::<SosRecord>(v).unwrap(), h);
        let p = SosRecord {
            raised: SosFrom::Person {
                person_id: "U17".into(),
                person: "Lee Ann".into(),
            },
            position: Some(serde_json::json!({"lat": 1.5, "lon": 2.0})),
            ..sos(2)
        };
        let bytes = serde_json::to_vec(&p).unwrap();
        assert_eq!(serde_json::from_slice::<SosRecord>(&bytes).unwrap(), p);
        assert!(p.raised.handset_id().is_none());
        assert!(p.raised.is_same(&p.raised) && !p.raised.is_same(&h.raised));
    }

    /// While the store takes no writes, what is handed in is kept (said in the status, no
    /// reader held up, no change made to what isn't written) and written in its order
    /// once it does.
    #[test]
    fn what_cant_be_written_is_kept_and_written_later() {
        let d = dir("refused");
        let s = Store::open_with(&d, None, quick()).unwrap();
        let told = Arc::new(Mutex::new(Vec::new()));
        let t2 = told.clone();
        s.on_indexed(move |id| t2.lock_ok().push(id));
        s.add_message("c:1", "ann", "before", 1).unwrap();
        s.flush().unwrap();
        assert_eq!(s.write_status(), WriteStatus::default());
        s.refuse_writes(true);
        // (More than one write's worth.)
        for i in 0..600 {
            s.add_message("c:1", "ann", &format!("m{i}"), 2 + i)
                .unwrap();
        }
        let id = s.next_transmission().unwrap();
        s.put_transmission_when_recorded(move || Some(entry(id)));
        s.put_sos(&sos(s.next_sos()));
        assert!(s.flush().is_err());
        let w = s.write_status();
        assert_eq!((w.waiting, w.lost), (602, 0));
        assert!(w.last_error.is_some() && w.failing_since_ms.is_some());
        assert_eq!(texts(&s), ["before"], "what is written");
        assert!(s.transmission(id).is_err(), "not known to be missing");
        assert!(s.remove_transmission(id).is_err());
        assert!(s.prune(i64::MAX).is_err());
        assert!(told.lock_ok().is_empty());
        s.refuse_writes(false);
        written(&s);
        assert_eq!(s.write_status(), WriteStatus::default());
        let want: Vec<String> = std::iter::once("before".to_owned())
            .chain((0..600).map(|i| format!("m{i}")))
            .collect();
        assert_eq!(texts(&s), want);
        assert_eq!(s.transmission(id).unwrap(), Some(entry(id)));
        assert_eq!(*told.lock_ok(), [id]);
        assert_eq!(s.sos_records(0, i64::MAX).unwrap().len(), 1);
        assert!(!d.join(WAITING_FILE).exists());
    }

    /// A recording whose file isn't closed (its disk doesn't answer) holds up nothing else:
    /// messages are written and read, the status says why it waits, and once the disk
    /// answers it is listed.
    #[test]
    fn a_disk_that_doesnt_answer_holds_up_its_recordings_alone() {
        let d = dir("disk-away");
        let writes = WriteSettings {
            flush_wait: std::time::Duration::from_millis(200),
            ..quick()
        };
        let s = Store::open_with(&d, None, writes).unwrap();
        let (go, answers) = mpsc::channel::<()>();
        let id = s.next_transmission().unwrap();
        s.put_transmission_when_recorded(move || {
            let _ = answers.recv();
            Some(entry(id))
        });
        s.add_message("c:1", "ann", "meanwhile", 1).unwrap();
        assert!(s.flush().is_err());
        assert_eq!(texts(&s), ["meanwhile"]);
        assert!(s.transmission(id).is_err(), "not known to be missing");
        assert_eq!(s.write_status().last_error.as_deref(), Some(DISK_AWAY));
        go.send(()).unwrap();
        written(&s);
        assert_eq!(s.transmission(id).unwrap(), Some(entry(id)));
        assert_eq!(s.write_status(), WriteStatus::default());
    }

    /// A stop while the store takes no writes: what waited is written at the next start,
    /// marked for the bucket, its numbers not given again; an entry changed since isn't
    /// put back as it was.
    #[test]
    fn what_waits_at_a_stop_is_written_at_the_next_start() {
        let d = dir("refused-stop");
        {
            let s = Store::open_with(&d, None, quick()).unwrap();
            s.put_transmission(&Transmission {
                protected: true,
                ..entry(1)
            })
            .unwrap();
            s.put_sos(&SosRecord {
                ack_ms: Some(5),
                ..sos(1)
            });
            s.flush().unwrap();
            s.refuse_writes(true);
            s.add_message("c:1", "ann", "late", 1).unwrap();
            s.put_transmission(&entry(1)).unwrap();
            s.put_transmission_when_recorded(|| Some(entry(2)));
            s.put_sos(&sos(1));
            s.put_sos(&sos(2));
        }
        assert!(d.join(WAITING_FILE).exists());
        let s = Store::open_with(&d, None, quick()).unwrap();
        assert_eq!(s.next_transmission().unwrap(), 3);
        assert_eq!(s.next_sos(), 3);
        assert_eq!(s.add_message("c:1", "ann", "after", 2).unwrap().seq, 2);
        // (Not before it is asked for: the hooks come first.)
        s.flush().unwrap();
        assert!(d.join(WAITING_FILE).exists());
        assert_eq!(s.transmission(2).unwrap(), None);
        s.on_recorded(|_| {});
        s.take_up_waiting();
        s.flush().unwrap();
        assert!(!d.join(WAITING_FILE).exists());
        assert_eq!(texts(&s), ["late", "after"]);
        assert!(s.transmission(1).unwrap().unwrap().protected);
        assert!(s.transmission(2).unwrap().is_some());
        assert_eq!(s.clip_uploads().unwrap(), [2]);
        let open: Vec<u64> = s.open_sos(0).unwrap().0.iter().map(|r| r.key).collect();
        assert_eq!(open, [2]);
    }

    /// Where a recording is being put is noted before it is: put elsewhere the next time, or
    /// removed before it was confirmed, what the first try may have left is to be removed.
    #[test]
    fn an_upload_not_confirmed_is_not_forgotten() {
        let d = dir("put-to");
        let s = Store::open_with(&d, None, quick()).unwrap();
        s.on_recorded(|_| {});
        s.put_transmission_when_recorded(|| Some(entry(1)));
        s.flush().unwrap();
        assert_eq!(s.clip_uploads().unwrap(), [1]);
        let at = |key: &str, location: &str| ClipAt {
            key: key.into(),
            place: Some(ClipPlace {
                location: location.into(),
                folder: "voice".into(),
            }),
        };
        let (one, renamed, other) = (at("gate/1", "a"), at("door/1", "a"), at("door/1", "b"));
        assert_eq!(s.clip_upload_to(1, &one).unwrap(), PutTo::Go);
        assert_eq!(s.clip_upload_to(1, &one).unwrap(), PutTo::Go);
        assert!(s.clip_deletes().unwrap().is_empty());
        // Its channel's name changed; then the setting.
        assert_eq!(s.clip_upload_to(1, &renamed).unwrap(), PutTo::Moved);
        assert_eq!(s.clip_deletes().unwrap(), std::slice::from_ref(&one));
        assert_eq!(s.clip_upload_to(1, &other).unwrap(), PutTo::Moved);
        assert_eq!(s.clip_uploads().unwrap(), [1]);
        // Back to where an object is still to be removed: only once it is.
        assert_eq!(s.clip_upload_to(1, &renamed).unwrap(), PutTo::Wait);
        // Removed: one key in two places, each removed by itself.
        s.remove_transmission(1).unwrap();
        assert!(s.clip_uploads().unwrap().is_empty());
        let mut owed = s.clip_deletes().unwrap();
        owed.sort();
        assert_eq!(owed, [renamed.clone(), other.clone(), one.clone()]);
        s.clip_delete_done(&renamed).unwrap();
        assert!(!s.clip_delete_owed(&renamed).unwrap());
        assert!(s.clip_delete_owed(&other).unwrap() && s.clip_delete_owed(&one).unwrap());
    }

    /// Past what is kept waiting a message is refused, told to its sender; an SOS and a
    /// recording's entry still have room, then are counted as lost.
    #[test]
    fn what_waits_is_bounded() {
        let d = dir("refused-full");
        let few = WriteSettings {
            waiting_max: 4 * ENTRY_SIZE,
            ..quick()
        };
        let s = Store::open_with(&d, None, few).unwrap();
        s.refuse_writes(true);
        let taken = (0..10)
            .filter(|i| s.add_message("c:1", "ann", "hi", *i).is_ok())
            .count();
        assert_eq!(taken, 3);
        assert_eq!(s.write_status().lost, 0);
        for k in 1..=10 {
            s.put_sos(&sos(k));
        }
        let w = s.write_status();
        assert_eq!((w.waiting, w.lost), (7, 6));
        s.refuse_writes(false);
        written(&s);
        assert_eq!(texts(&s).len(), 3);
        assert_eq!(s.sos_records(0, i64::MAX).unwrap().len(), 4);
        assert_eq!(s.add_message("c:1", "ann", "again", 20).unwrap().seq, 4);
    }

    /// A waveform.
    fn waveform(pairs: &str) -> Peaks {
        Peaks {
            per_s: 50,
            pairs: pairs.into(),
        }
    }

    /// A transcript in `language`.
    fn words(language: &str) -> Transcript {
        Transcript {
            language: language.into(),
            model: "small".into(),
            made_ms: 1,
            duration_ms: 1,
            text: "copy that".into(),
            segments: Vec::new(),
        }
    }

    /// The three ways a recording goes (removed, removed unless protected, by its age) each
    /// leave nothing of it: its entry, that its sound is here, its waveform, its transcripts,
    /// its mark to be sent; what was or may have been put in the bucket is owed. Who listened
    /// to it is kept, and so is all of a recording that stays.
    #[test]
    fn a_recording_goes_whole_each_way() {
        type Way = fn(&Store);
        let ways: [(&str, Way); 3] = [
            ("removed", |s| {
                for id in [1, 2] {
                    assert_eq!(s.remove_transmission(id).unwrap().unwrap().id, id);
                }
            }),
            ("unprotected", |s| {
                for id in [1, 2] {
                    let gone = s.remove_unprotected(id).unwrap();
                    assert!(matches!(gone, Removal::Gone(t) if t.id == id));
                }
            }),
            ("aged", |s| {
                let gone = s.prune(500).unwrap();
                assert_eq!(gone.iter().map(|g| g.0).collect::<Vec<_>>(), [1, 2]);
                assert_eq!((&gone[0].1, &gone[1].1), (&None, &Some(put(2))));
            }),
        ];
        fn put(id: u64) -> ClipAt {
            ClipAt {
                key: format!("gate/{id}"),
                place: Some(ClipPlace {
                    location: "a".into(),
                    folder: "voice".into(),
                }),
            }
        }
        for (name, way) in ways {
            let d = dir(&format!("whole-{name}"));
            let s = Store::open_with(&d, None, quick()).unwrap();
            s.on_recorded(|_| {});
            for id in [1, 2, 3] {
                let end_ms = if id == 3 { 1000 } else { 2 };
                s.put_transmission_when_recorded(move || {
                    Some(Transmission {
                        end_ms,
                        ..entry(id)
                    })
                });
            }
            s.flush().unwrap();
            assert_eq!(s.transmission_ids().unwrap().len(), 3);
            for id in [1, 2, 3] {
                assert!(
                    s.set_analysis(id, Some(waveform("AAAA")), Some(-20.0))
                        .unwrap()
                );
                for language in ["en", "es"] {
                    assert!(s.put_transcript(id, &words(language)).unwrap());
                }
                assert_eq!(s.clip_upload_to(id, &put(id)).unwrap(), PutTo::Go);
                s.add_listened(id, "Sam", 1, None).unwrap();
            }
            // (The second is in the bucket, the first on its way there.)
            assert!(s.set_object(2, &put(2), 10).unwrap());
            way(&s);
            let here = s.sounds_here();
            for id in [1, 2] {
                assert_eq!(s.transmission(id).unwrap(), None, "{name}");
                assert!(s.transcripts_of(id).unwrap().is_empty(), "{name}");
                let peaks = s.kv.read(|r| r.get(PEAKS, &id)).unwrap();
                assert_eq!(peaks, None, "{name}");
                assert_eq!(here.has(id), Some(false), "{name}");
            }
            assert_eq!(s.clip_uploads().unwrap(), [3], "{name}");
            let mut owed = s.clip_deletes().unwrap();
            owed.sort();
            assert_eq!(owed, [put(1), put(2)], "{name}");
            assert_eq!(s.transcripts_of(3).unwrap().len(), 2, "{name}");
            let third = s.transmission_with_peaks(3).unwrap().unwrap();
            assert_eq!(third.peaks, Some(waveform("AAAA")), "{name}");
            assert_eq!(here.has(3), Some(true), "{name}");
            let all = ListenedPick {
                limit: 10,
                ..Default::default()
            };
            assert_eq!(s.listened(&all).unwrap().len(), 3, "{name}");
        }
    }

    /// The clean-up goes in small writes: each is told, it stops when asked to, and the next
    /// one takes what was left. What was protected meanwhile stays.
    #[test]
    fn the_clean_up_goes_in_small_writes_and_stops_when_asked() {
        let d = dir("batches");
        let s = Store::open_with(&d, None, quick()).unwrap();
        let many = PRUNE_BATCH as u64 * 2 + 1;
        for id in 1..=many {
            s.put_transmission(&entry(id)).unwrap();
            s.add_message("c:1", "ann", "old", 1).unwrap();
        }
        s.add_message("c:1", "ann", "new", 1000).unwrap();
        s.flush().unwrap();
        // Stopped after the first write.
        let mut told = Vec::new();
        s.prune_batches(500, |gone| {
            told.push(gone.len());
            false
        })
        .unwrap();
        assert_eq!(told, [PRUNE_BATCH]);
        assert_eq!(
            s.transmission_ids().unwrap().len() as u64,
            many - PRUNE_BATCH as u64
        );
        assert_eq!(s.history("c:1", 1000).unwrap().len() as u64, many + 1);
        // The rest; the last one protected once the clean-up has begun.
        let mut ids = Vec::new();
        s.prune_batches(500, |gone| {
            if ids.is_empty() {
                s.set_protected(many, Some(("ann", 1))).unwrap();
            }
            ids.extend(gone.into_iter().map(|g| g.0));
            true
        })
        .unwrap();
        let want: Vec<u64> = (PRUNE_BATCH as u64 + 1..many).collect();
        assert_eq!(ids, want);
        assert_eq!(s.sounds_here().has(many - 1), Some(false));
        assert!(s.transmission(many).unwrap().is_some_and(|t| t.protected));
        assert_eq!(texts(&s), ["new"]);
    }

    /// Where the three ways differ: an entry that can't be read is removed when asked by its
    /// number, is missing to a removal that must know it isn't protected, and is no recording
    /// of any age.
    #[test]
    fn an_entry_that_cant_be_read_goes_only_when_named() {
        let d = dir("unread");
        let s = Store::open_with(&d, None, quick()).unwrap();
        s.kv.write(|w| {
            w.insert(TRANSMISSIONS, &4, &b"noise"[..])?;
            w.insert(CLIP_UPLOADS, &4, &[][..])
        })
        .unwrap();
        let rows = || s.kv.read(|r| r.len(TRANSMISSIONS)).unwrap();
        assert!(s.prune(i64::MAX).unwrap().is_empty());
        assert_eq!(s.remove_unprotected(4).unwrap(), Removal::Missing);
        assert_eq!((rows(), s.clip_uploads().unwrap()), (1, vec![4]));
        assert_eq!(s.remove_transmission(4).unwrap(), None);
        assert_eq!((rows(), s.clip_uploads().unwrap()), (0, vec![]));
    }

    /// A waveform is kept by itself: read when asked for, not with the entry. One an entry
    /// carries from before is given all the same, until it is made again, and goes with it.
    #[test]
    fn waveforms_are_read_when_asked_for() {
        let d = dir("peaks");
        let s = Store::open_with(&d, None, quick()).unwrap();
        s.put_transmission(&entry(1)).unwrap();
        s.put_transmission(&Transmission {
            peaks: Some(waveform("AH+B")),
            analysed: true,
            ..entry(2)
        })
        .unwrap();
        s.put_transmission(&entry(3)).unwrap();
        assert!(
            s.set_analysis(1, Some(waveform("AAAA")), Some(-20.0))
                .unwrap()
        );
        assert!(!s.set_analysis(9, Some(waveform("AAAA")), None).unwrap());
        let peaks = || -> Vec<Option<String>> {
            let all = s.transmissions_with_peaks(&Pick::default(), |_| true);
            let pairs = |t: Transmission| t.peaks.map(|p| p.pairs);
            all.unwrap().into_iter().map(pairs).collect()
        };
        let some = |p: &str| Some(p.to_owned());
        assert_eq!(peaks(), [some("AAAA"), some("AH+B"), None]);
        // Not in the entry, whose other fields are as they were.
        let t = s.transmission(1).unwrap().unwrap();
        assert_eq!(
            (t.peaks, t.loudness_db, t.analysed),
            (None, Some(-20.0), true)
        );
        let rows = || s.kv.read(|r| r.len(PEAKS)).unwrap();
        assert_eq!(rows(), 1, "none for a recording there is none of");
        // What the entry carries stays as it is through another change of it.
        s.set_protected(2, Some(("ann", 5))).unwrap().unwrap();
        assert_eq!(peaks()[1], some("AH+B"));
        // Made again: the new one, the old no longer in the entry.
        assert!(s.set_analysis(2, Some(waveform("AQID")), None).unwrap());
        assert_eq!(peaks()[1], some("AQID"));
        assert_eq!(s.transmission(2).unwrap().unwrap().peaks, None);
        assert!(s.set_analysis(2, None, None).unwrap());
        assert_eq!(peaks()[1], None);
        // An entry put in place of another brings its own waveform, or none.
        s.put_transmission(&entry(1)).unwrap();
        assert_eq!(peaks(), [None, None, None]);
        assert_eq!(rows(), 0);
    }
}
