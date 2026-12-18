//! Sync of chosen top-level sets between campuses, through a shared place
//! (idn-extensions.md §E.12.11.3): a folder on a cloud remote, an on-site S3 store or a
//! plain folder on a share. Campuses never reach each other; each writes what changed in
//! its synced sets to the place and reads what the others wrote, so it works behind any
//! firewall and while a campus is offline (it catches up when it's back).
//!
//! What a synced set takes along: its sets under it, their items (with the items attached
//! to them), the items' titles, tags, kinds and programs' data, merges (as aliases),
//! deletes, and holders' in-use marks (so a delete at one campus warns about a use at
//! another). Items keep the same ids at every campus. Where a file sits is each campus's
//! own: a new item comes in under a folder named after the top-level set. A recording
//! (a desk's multitrack, [`crate::recording`]) and a file in the library's exports
//! ([`index::EXPORTS`]) never travel, in a synced set or not ([`Entry::local_only`]).
//!
//! The place, per synced set (named by the top-level set's id):
//! - `SET/c/CAMPUS/NNNNNNNNNNNN`: a campus's changes, numbered batches (CBOR, as the
//!   index's own records);
//! - `SET/c/CAMPUS/about`: the campus's name, the set's name and its holders' marks;
//! - `SET/c/CAMPUS/seen`: when the campus was last at the place (Unix ms by its own
//!   clock, as text), written at most every [`SEEN_EVERY`];
//! - `SET/f/SHA256`: the files' bytes, once each.
//!
//! Each campus keeps, per item and set, the state last agreed (what it sent or took). A
//! change it sends says the state it was made against; one that comes in made against
//! another while this campus changed the item too is not picked: both kept, the item
//! `needs_choice` ([`SetSync::choose`]). Sets are merged instead (items and sets added and
//! removed on both sides kept). An item's entry arrives before its bytes: it says "not
//! here" (`away`) until they have come.
//!
//! The size limit ([`Index::sync_max_mb`]): a file over it travels as an entry only. The
//! campus that has it sends its bytes to the place only when another campus asks for them
//! (`wants` in that campus's `about`: the files it waits for that the place hasn't got);
//! a campus fetches one over its own limit only when it is pinned or asked for there.

use crate::META_DIR;
use crate::index::{self, Entry, Index, Set};
use idn_common::sync::LockOk as _;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A change is sent this long after it was made at most (changes meanwhile go together).
pub const SEND_AFTER: Duration = Duration::from_secs(5);
/// How often the place is looked at for other campuses' changes.
pub const LOOK_EVERY: Duration = Duration::from_secs(15);
/// A campus that asked what the place holds is given its place this long, syncing
/// nothing yet.
pub const LOOKING_FOR: Duration = Duration::from_secs(10 * 60);
/// A campus says it was at the place (its `seen`) at most this often per synced set, and
/// reads each other campus's at most this often.
pub const SEEN_EVERY: Duration = Duration::from_secs(15 * 60);
/// At most this many changes in one batch (a big set sent the first time: several)…
const BATCH_MAX: usize = 2000;
/// …and at most this many bytes, well inside what a cloud place reads whole (2 MiB).
const BATCH_BYTES: usize = 1 << 20;
/// The sync's own state, in the library's [`META_DIR`].
const STATE_FILE: &str = "sync.json";
/// At most this many files asked for in a campus's `about` at once (the rest after them).
const MAX_WANTS: usize = 1000;
/// Files on their way in, in the library's [`META_DIR`].
const INCOMING_DIR: &str = "sync-incoming";
/// What a change that came from another campus is said to be by (the trash's `by`).
const BY: &str = "sync";

/// A shared place: where campuses leave their changes and files for each other. Paths
/// are relative to the place, `/` between folders.
pub trait Place: Send + Sync {
    /// Writes `data` as the file at `path` (whole, or not at all).
    fn put(&self, path: &str, data: &[u8]) -> io::Result<()>;
    /// The file at `path`; `None` when there is none.
    fn get(&self, path: &str) -> io::Result<Option<Vec<u8>>>;
    /// The names in folder `dir` (a missing folder: none).
    fn list(&self, dir: &str) -> io::Result<Vec<String>>;
    /// Whether there is a file at `path`.
    fn exists(&self, path: &str) -> io::Result<bool>;
    /// Copies the local file `local` to `path`.
    fn upload(&self, local: &Path, path: &str) -> io::Result<()>;
    /// Copies the file at `path` to the local file `local`.
    fn download(&self, path: &str, local: &Path) -> io::Result<()>;
    /// Whether this is inside the hours the place may be used in (always, without hours).
    fn in_hours(&self) -> bool {
        true
    }
    /// The library is closing: a transfer under way ends soon (with an error), and so does
    /// any after it.
    fn cancel(&self) {}
}

/// A plain folder as the place (a share on site, or a test's folder).
pub struct FolderPlace {
    root: PathBuf,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl FolderPlace {
    pub fn new(root: impl Into<PathBuf>) -> FolderPlace {
        FolderPlace {
            root: root.into(),
            cancelled: Arc::default(),
        }
    }

    /// One that ends its transfers when `flag` is set (a library's closing).
    fn cancelled_by(mut self, flag: Arc<std::sync::atomic::AtomicBool>) -> FolderPlace {
        self.cancelled = flag;
        self
    }

    /// Copies `from` to `to` a piece at a time, ending at [`Place::cancel`] (a big file
    /// on a slow share doesn't hold up the library's closing).
    fn copy(&self, from: &Path, to: &Path) -> io::Result<()> {
        use std::io::{Read as _, Write as _};
        let mut r = std::fs::File::open(from)?;
        let mut w = std::fs::File::create(to)?;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            if self.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "the library is closing",
                ));
            }
            let n = r.read(&mut buf)?;
            if n == 0 {
                return w.flush();
            }
            w.write_all(&buf[..n])?;
        }
    }

    fn at(&self, path: &str) -> io::Result<PathBuf> {
        if path.split('/').any(|p| p == ".." || p == ".") || path.starts_with('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a path in the place",
            ));
        }
        Ok(self.root.join(path))
    }
}

impl Place for FolderPlace {
    fn put(&self, path: &str, data: &[u8]) -> io::Result<()> {
        idn_common::fsutil::write_atomic(&self.at(path)?, data)
    }

    fn get(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        match std::fs::read(self.at(path)?) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        let rd = match std::fs::read_dir(self.at(dir)?) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut names = Vec::new();
        for e in rd {
            let n = e?.file_name().to_string_lossy().into_owned();
            // (Files on their way in: not there yet.)
            if !n.starts_with('.') {
                names.push(n);
            }
        }
        names.sort();
        Ok(names)
    }

    fn exists(&self, path: &str) -> io::Result<bool> {
        Ok(self.at(path)?.is_file())
    }

    fn upload(&self, local: &Path, path: &str) -> io::Result<()> {
        let to = self.at(path)?;
        if let Some(d) = to.parent() {
            std::fs::create_dir_all(d)?;
        }
        let part = to.with_file_name(format!(
            ".{}.part",
            to.file_name().unwrap_or_default().to_string_lossy()
        ));
        if let Err(e) = self.copy(local, &part) {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        std::fs::rename(&part, &to)
    }

    fn download(&self, path: &str, local: &Path) -> io::Result<()> {
        self.copy(&self.at(path)?, local)
    }

    fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Which way a synced set goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Changes sent and taken.
    #[default]
    Both,
    /// Only sent (this campus is where the set is made).
    Publish,
    /// Only taken.
    Take,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Both => "both",
            Mode::Publish => "publish",
            Mode::Take => "take",
        }
    }

    pub fn of(s: &str) -> Option<Mode> {
        Some(match s {
            "both" => Mode::Both,
            "publish" => Mode::Publish,
            "take" => Mode::Take,
            _ => return None,
        })
    }

    fn sends(self) -> bool {
        self != Mode::Take
    }

    fn takes(self) -> bool {
        self != Mode::Publish
    }
}

/// An item's file to fetch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Fetch {
    sha256: String,
    /// Why the last try failed ("" none yet).
    why: String,
}

/// One synced set, as this campus knows it.
#[derive(Debug, Clone, Default)]
struct Link {
    mode: Mode,
    /// This campus's next batch's number.
    next: u64,
    /// Per other campus, the last batch taken.
    read: BTreeMap<String, u64>,
    /// Per item, its state last agreed (hashed, [`item_json`]).
    base: BTreeMap<String, String>,
    /// Per set, its state last agreed ([`set_json`]).
    sets: BTreeMap<String, Value>,
    /// Per set, its last few states (sent or taken): what two campuses' changes made at
    /// once started from, to merge them.
    hist: BTreeMap<String, VecDeque<Value>>,
    /// Items another campus changed while this one did too: theirs, waiting for a choice
    /// (`{"from", "now", "name"}`).
    choices: BTreeMap<String, Value>,
    /// Items whose choice was made here and sent, until another campus's change of them
    /// comes: the hashes of the version kept and of the other (`{"kept", "other"}`). Two
    /// campuses choosing differently at once is seen by it.
    chose: BTreeMap<String, Value>,
    /// Per other campus, what it says of itself (`{"name", "set", "marks"}`).
    far: BTreeMap<String, Value>,
    /// The hash of what this campus last said of itself.
    told: String,
    /// The files known to be in the place, by SHA-256.
    files: BTreeSet<String>,
    /// Items whose bytes are on their way in.
    fetch: BTreeMap<String, Fetch>,
    /// Of those, the files (SHA-256s) the place hasn't got: asked for in this campus's
    /// `about`, so the campus that has one sends it (one over its size limit too).
    missing: BTreeSet<String>,
    /// Deletes stay local: one made at another campus deletes nothing here, one made
    /// here nothing anywhere else.
    local: bool,
    /// What this campus deleted while deletes stay local (an item, a set under the top,
    /// an entry): `{"what", "name", "at", "set"?}`. The other campuses keep theirs; a
    /// change of theirs to it is passed over here until it is taken again.
    left: BTreeMap<String, Value>,
    /// What another campus deleted and this one kept (deletes local here, travelling
    /// there): this campus's own from then on, no longer sent or taken (`{"what"}`).
    own: BTreeMap<String, Value>,
    /// Per item, set or entry, the campuses that no longer have it: since when, by whom,
    /// and why it is kept here ([`Gone`]).
    gone: BTreeMap<String, BTreeMap<String, Gone>>,
    /// The last change another campus made to what isn't taken here now (something left,
    /// or in a set left out): `{"from", "r"}`, taken in when it is taken again.
    parked: BTreeMap<String, Value>,
    /// Sets under the top left out here: nothing of them, nor of the sets under them, is
    /// sent or taken.
    out: BTreeSet<String>,
    /// Notes still to send (`back`: a thing taken again).
    notes: Vec<Value>,
    /// What was deleted here for every campus (asked so with that delete): sent as a
    /// delete that travels, whatever `local` says, then forgotten.
    ev: BTreeSet<String>,
    /// Who deleted what here and when (`{"by", "at"}` by id; only what this link agreed):
    /// said with the delete, then forgotten.
    del: BTreeMap<String, Value>,
    /// What sync deleted here, another campus's delete taken in (`{"id", "what", "name",
    /// "at", "by", "campus", "everywhere"}`), the newest last: at most [`DELETED_KEPT`].
    deleted: VecDeque<Value>,
    /// A delete another campus made for every campus is refused here (the thing kept
    /// as this campus's own); not so: it is deleted here too, into this campus's trash.
    refuse: bool,
    /// Sets of which a change came as what changed only ([`changes`]) and the state it
    /// was made from isn't known here (its hash): asked for whole in this campus's
    /// `about`.
    need: BTreeMap<String, String>,
    /// The asks for a whole set answered (campus, set and hash, as one string): not
    /// kept through a restart, when one is answered once more.
    answered: BTreeSet<String>,
    /// Goes up whenever anything of this link changes that says how a set is seen by
    /// the other campuses (what is agreed, left, kept apart, taken in).
    turn: u64,
    /// Large sets found as agreed, each as it was then and the `turn` it was found in:
    /// one that is still the same in the same turn has nothing to send, and is not
    /// looked through again ([`SAME_FROM`]). Not kept through a restart.
    same: std::cell::RefCell<BTreeMap<String, (u64, Set)>>,
    /// Per other campus, when something new of it was last read here (changes, its batch
    /// number moved, what it says of itself changed; Unix ms, this campus's clock).
    news: BTreeMap<String, u64>,
    /// Per other campus, what its `seen` said (Unix ms, that campus's clock; `None`: no
    /// such file) and when it was read here (Unix ms): read at most every
    /// [`SEEN_EVERY`]. Not kept through a restart.
    seen: BTreeMap<String, (Option<u64>, u64)>,
    /// When this campus last wrote its own `seen` (Unix ms). Not kept through a restart.
    seen_put: u64,
    /// When this campus last finished a pass of the set without an error (Unix ms). Not
    /// kept through a restart.
    last_pass: Option<u64>,
    /// How many passes of the set finished without an error. Not kept through a restart.
    passes: u64,
    /// The library's change number ([`Index::seq`]) when the last such pass worked out
    /// what to send: a change after it is not sent yet. `None`: no pass since the library
    /// started or the link changed. Not kept through a restart.
    sent_seq: Option<u64>,
}

impl Link {
    /// Whether nothing is kept from the other campuses here or held back from them (the
    /// plain case: no views to make).
    fn plain(&self) -> bool {
        self.left.is_empty() && self.own.is_empty() && self.out.is_empty()
    }

    /// Whether media item `item` was taken out of set `set` at this campus only (the
    /// other campuses keep it in theirs).
    fn took_out(&self, set: &str, item: &str) -> bool {
        self.left.contains_key(&out_key(set, item))
    }

    /// The media items taken out of set `set` at this campus only.
    fn taken_out(&self, set: &str) -> Vec<String> {
        self.left
            .values()
            .filter(|k| k["what"] == "set_item" && k["set"] == set)
            .filter_map(|k| k["item"].as_str().map(str::to_owned))
            .collect()
    }

    /// The campuses that no longer have `id`: `[{"campus", "name", "at", "by",
    /// "everywhere", "kept"}]` ([`Gone::to_answer`]).
    fn gone_at(&self, id: &str) -> Option<Value> {
        let g = self.gone.get(id).filter(|g| !g.is_empty())?;
        Some(Value::Array(
            g.iter()
                .map(|(c, g)| {
                    let name = self.far.get(c).map_or(Value::Null, |a| a["name"].clone());
                    let mut v = g.to_answer();
                    v["campus"] = json!(c);
                    v["name"] = name;
                    v
                })
                .collect(),
        ))
    }

    /// Campus `from` no longer has `id`, kept here as `g` says.
    fn mark_gone(&mut self, id: &str, from: &str, g: Gone) {
        self.gone
            .entry(id.to_owned())
            .or_default()
            .insert(from.to_owned(), g);
    }

    /// What sync deleted here (`d`: [`Link::deleted`]'s form), the oldest let go of past
    /// [`DELETED_KEPT`].
    fn note_deleted(&mut self, d: Value) {
        self.deleted.push_back(d);
        while self.deleted.len() > DELETED_KEPT {
            self.deleted.pop_front();
        }
    }

    /// Whether this link agreed `id` with the other campuses (an item, a set, or an entry
    /// or folder of one, or a media item in one as [`out_key`] names it): a delete of it
    /// is said to them.
    fn agreed(&self, id: &str) -> bool {
        if let Some((set, item)) = id.split_once('/') {
            return self.sets.get(set).is_some_and(|a| {
                a["items"]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|x| x == item))
            });
        }
        self.base.contains_key(id)
            || self.sets.contains_key(id)
            || self
                .sets
                .values()
                .any(|s| s["entries"].get(id).is_some() || s["folders"].get(id).is_some())
    }

    /// Who deleted `id` here and when, as said with the delete (`{"by", "at"}`): as
    /// recorded at the delete, else an item's as the trash has it; the time `at` when
    /// not known.
    fn who_deleted(&self, ix: &Index, id: &str, at: u64) -> (Value, u64) {
        if let Some(d) = self.del.get(id) {
            return (d["by"].clone(), d["at"].as_u64().unwrap_or(at));
        }
        match ix.trash.get(id) {
            Some(t) => (json!(t.by), t.at.saturating_mul(1000)),
            None => (Value::Null, at),
        }
    }

    /// Whether the bytes `sha` of item `id`, not here, can no longer come: not in the
    /// place, and every other campus has let the item go.
    fn unavailable(&self, id: &str, sha: &str) -> bool {
        let Some(g) = self.gone.get(id) else {
            return false;
        };
        !self.files.contains(sha)
            && !self.far.is_empty()
            && self.far.keys().all(|c| g.contains_key(c))
    }
}

/// What sync keeps of what it deleted here, per synced set, at most
/// ([`SetSync::deleted_here`]).
pub const DELETED_KEPT: usize = 500;

/// Why a thing another campus no longer has is kept here ([`Gone::kept`]).
mod kept {
    /// That campus let it go: its deletes stay local, so its delete never came here.
    pub const LET_GO: &str = "let_go";
    /// Deletes stay local here: the delete that came was not taken.
    pub const LOCAL: &str = "local";
    /// A delete made for every campus, refused here.
    pub const REFUSED: &str = "refused";
    /// Changed here since it was last agreed.
    pub const CHANGED_HERE: &str = "changed_here";
    /// Held in use here (an item, or an entry whose item is).
    pub const USED_HERE: &str = "used_here";
    /// Deleted here too, then put back from the trash here: back here only.
    pub const PUT_BACK: &str = "put_back";
}

/// Another campus no longer having a thing this campus still has ([`Link::gone`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Gone {
    /// Since when (Unix ms): the delete's own time when that campus said it, else when it
    /// came here.
    at: u64,
    /// Who deleted it there, when said (as the trash's `by`: `MACHINE (user)`).
    by: Option<String>,
    /// It was deleted there for every campus.
    everywhere: bool,
    /// Why it is kept here ([`kept`]; "" not known: kept before this was said).
    kept: String,
}

impl Gone {
    /// One from record `r` that campus sent (its `by`, its `at` else now), kept here for
    /// reason `kept`.
    fn of(r: &Value, kept: &str) -> Gone {
        Gone {
            at: r["at"].as_u64().filter(|a| *a > 0).unwrap_or_else(now_ms),
            by: r["by"].as_str().map(str::to_owned),
            everywhere: r["ev"] == true,
            kept: kept.to_owned(),
        }
    }

    /// As kept in the state: `{"at", "by"?, "ev"?, "kept"?}`.
    fn to_json(&self) -> Value {
        let mut v = json!({ "at": self.at });
        if let Some(b) = &self.by {
            v["by"] = json!(b);
        }
        if self.everywhere {
            v["ev"] = json!(true);
        }
        if !self.kept.is_empty() {
            v["kept"] = json!(self.kept);
        }
        v
    }

    /// As kept (a plain number: only its time, as kept before the rest was).
    fn from_json(v: &Value) -> Option<Gone> {
        if let Some(at) = v.as_u64() {
            return Some(Gone {
                at,
                ..Gone::default()
            });
        }
        Some(Gone {
            at: v["at"].as_u64()?,
            by: v["by"].as_str().map(str::to_owned),
            everywhere: v["ev"] == true,
            kept: v["kept"].as_str().unwrap_or("").to_owned(),
        })
    }

    /// As answered: `{"at", "by", "everywhere", "kept"}` (`by`, `kept` null when not
    /// known).
    fn to_answer(&self) -> Value {
        json!({"at": self.at, "by": self.by, "everywhere": self.everywhere,
            "kept": (!self.kept.is_empty()).then_some(&self.kept)})
    }
}

/// Now, in Unix ms.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// One holder's pins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Pins {
    ids: BTreeSet<String>,
    sets: BTreeSet<String>,
    /// Per set, kinds of entry: the content of every entry of those kinds in that set and
    /// the sets under it, without the sets' media items.
    kinds: BTreeMap<String, BTreeSet<String>>,
}

impl Pins {
    /// How many pins: items, sets, and each kind pinned in a set.
    fn count(&self) -> usize {
        self.ids.len() + self.sets.len() + self.kinds.values().map(BTreeSet::len).sum::<usize>()
    }
}

/// At most this many pins (items, sets and kinds in a set) a holder…
pub const MAX_PINS: usize = 10_000;
/// …and this many holders pinning.
pub const MAX_PIN_HOLDERS: usize = 64;

/// The sync's settings and state, kept in [`STATE_FILE`].
#[derive(Debug, Clone, Default)]
struct State {
    /// This campus's id in the place (made once).
    campus: String,
    /// Its name, as other campuses show it.
    name: String,
    /// Index changes all day (default), or only inside the place's hours.
    index_in_hours: bool,
    /// A plain folder as the place (a share on site), when no other is given; "" none.
    folder: String,
    /// On-demand: an item another campus shares comes as an entry only; its file is
    /// fetched when pinned or asked for ([`SetSync::pins`], [`SetSync::fetch`]). Off: every
    /// file comes (a full copy).
    on_demand: bool,
    /// Per holder, the items and sets it pins (kept here and fetched ahead).
    pins: BTreeMap<String, Pins>,
    /// Items asked for ([`SetSync::fetch`]) until they have come.
    wanted: BTreeSet<String>,
    links: BTreeMap<String, Link>,
}

/// Sync of a library's chosen sets: [`SetSync::step`] for the index's changes (every few
/// seconds), [`SetSync::files_step`] for the files' bytes (on a thread of its own: a big file
/// doesn't hold up the index's changes).
pub struct SetSync {
    file: PathBuf,
    incoming: PathBuf,
    state: Mutex<State>,
    place: Mutex<Option<Arc<dyn Place>>>,
    /// One step of each kind at a time.
    stepping: Mutex<()>,
    moving: Mutex<()>,
    /// The library's folder.
    dir: PathBuf,
    /// Bytes kept free on the library's disk: a file is fetched only with room for it
    /// beyond them (on-demand: unpinned files let go of first). 0: not looked at.
    keep_free: std::sync::atomic::AtomicU64,
    /// The library is closing: file transfers stop between files (a folder place's
    /// within the one under way).
    stopping: Arc<std::sync::atomic::AtomicBool>,
    /// When the place's sets were last asked for (Unix seconds): a campus that syncs
    /// nothing yet is given its place for a while, to choose a set to take.
    asked: std::sync::atomic::AtomicU64,
}

impl SetSync {
    /// The sync of the library at `dir`: its state read back (a fresh one: a new campus
    /// id, named `name`).
    pub fn open(dir: &Path, name: &str) -> SetSync {
        let file = dir.join(META_DIR).join(STATE_FILE);
        let mut st = match idn_common::fsutil::load_saved(&file, |b| {
            serde_json::from_slice::<Value>(b)
                .ok()
                .map(|v| State::from_json(&v))
        }) {
            Ok(Some(st)) => st,
            Ok(None) => State::default(),
            Err(e) => {
                idn_open_protocol::log::log(&format!("library: sync: {e}"));
                State::default()
            }
        };
        if st.campus.is_empty() {
            st.campus = index::new_id();
        }
        if st.name.is_empty() {
            st.name = name.to_owned();
        }
        // (Files left on their way in by a stop: each is fetched whole again.)
        let incoming = dir.join(META_DIR).join(INCOMING_DIR);
        for f in std::fs::read_dir(&incoming).into_iter().flatten().flatten() {
            if f.file_name().to_string_lossy().ends_with(".part") {
                let _ = std::fs::remove_file(f.path());
            }
        }
        SetSync {
            file,
            incoming,
            state: Mutex::new(st),
            place: Mutex::new(None),
            stepping: Mutex::new(()),
            moving: Mutex::new(()),
            dir: dir.to_owned(),
            keep_free: std::sync::atomic::AtomicU64::new(0),
            stopping: Arc::default(),
            asked: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Bytes to keep free on the library's disk (0: not looked at).
    pub fn set_keep_free(&self, bytes: u64) {
        self.keep_free
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether `need` more bytes fit on the library's disk beyond what is kept free;
    /// on-demand, unpinned files let go of to make room ([`let_go`]).
    fn room(&self, index: &Mutex<Index>, need: u64) -> bool {
        let keep = self.keep_free.load(std::sync::atomic::Ordering::Relaxed);
        if keep == 0 {
            return true;
        }
        let fits = || {
            idn_open_protocol::diag::free_space(&self.dir)
                .is_none_or(|(free, _)| free >= need.saturating_add(keep))
        };
        if fits() {
            return true;
        }
        let mut ix = index.lock_ok();
        let st = self.state.lock_ok();
        let n = let_go(&mut ix, &st, &fits);
        if n > 0 {
            idn_open_protocol::log::log(&format!(
                "library: sync: {n} unpinned files let go of to make room (still listed, \
                 fetched again when asked for)"
            ));
        }
        fits()
    }

    /// The place to sync through (`None`: none, nothing synced).
    pub fn set_place(&self, place: Option<Arc<dyn Place>>) {
        *self.place.lock_ok() = place;
    }

    /// The place given, else the folder set ([`SetSync::set_options`]).
    fn place(&self) -> Option<Arc<dyn Place>> {
        if let Some(p) = self.place.lock_ok().clone() {
            return Some(p);
        }
        let f = self.state.lock_ok().folder.clone();
        (!f.is_empty()).then(|| {
            Arc::new(FolderPlace::new(f).cancelled_by(self.stopping.clone())) as Arc<dyn Place>
        })
    }

    fn save(&self, st: &State) {
        let b = serde_json::to_vec(&st.to_json()).unwrap_or_default();
        if let Err(e) = idn_common::fsutil::write_atomic(&self.file, &b) {
            idn_open_protocol::log::log(&format!("library: sync: {}: {e}", self.file.display()));
        }
    }

    /// This campus's name (shown at the others) and whether index changes wait for the
    /// place's hours (`false`: all day).
    /// `folder`: a plain folder (a full path) as the place when no other is given ("":
    /// none).
    pub fn set_options(
        &self,
        name: Option<&str>,
        index_in_hours: Option<bool>,
        folder: Option<&str>,
        on_demand: Option<bool>,
    ) -> Result<(), String> {
        if let Some(f) = folder
            && !f.is_empty()
            && !(Path::new(f).is_absolute() && Path::new(f).is_dir())
        {
            return Err(format!("folder: {f}: not a folder (a full path)"));
        }
        let mut st = self.state.lock_ok();
        if let Some(f) = folder {
            st.folder = f.to_owned();
        }
        if let Some(n) = name.filter(|n| !n.trim().is_empty()) {
            st.name = n.trim().chars().take(64).collect();
            // (Said again at the next step.)
            for l in st.links.values_mut() {
                l.told.clear();
            }
        }
        if let Some(h) = index_in_hours {
            st.index_in_hours = h;
        }
        if let Some(o) = on_demand {
            st.on_demand = o;
        }
        self.save(&st);
        Ok(())
    }

    /// Syncs top-level set `set` (`mode`), or stops (`None`: its state forgotten, the
    /// items stay). A set sent from here must be a top-level set here; one only taken
    /// may not be here yet (it comes).
    pub fn link(&self, ix: &Index, set: &str, mode: Option<Mode>) -> Result<(), String> {
        self.link_with(ix, set, mode, None)
    }

    /// As [`link`](Self::link), with whether deletes stay local (`Some(true)`: one made at
    /// another campus deletes nothing here and one made here nothing elsewhere;
    /// `Some(false)`: they travel; `None`: as it is, local for a set newly synced).
    pub fn link_with(
        &self,
        ix: &Index,
        set: &str,
        mode: Option<Mode>,
        local: Option<bool>,
    ) -> Result<(), String> {
        let mut st = self.state.lock_ok();
        let Some(mode) = mode else {
            st.links.remove(set);
            self.save(&st);
            return Ok(());
        };
        if set.len() != 16 || !set.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("set: a set's id".into());
        }
        match ix.sets.get(set) {
            Some(s) if s.parent.is_some() => {
                return Err("only a top-level set is synced (the sets under it go with it)".into());
            }
            None if mode.sends() && !mode.takes() => return Err("no such set".into()),
            _ => {}
        }
        let new = !st.links.contains_key(set);
        let l = st.links.entry(set.to_owned()).or_default();
        l.turn += 1;
        l.mode = mode;
        // (Said as pending until the next pass.)
        l.sent_seq = None;
        if let Some(local) = local.or(new.then_some(true)) {
            l.local = local;
        }
        self.save(&st);
        Ok(())
    }

    /// Leaves set `set`, under a synced top-level set, out of the sync here (`with`
    /// false: nothing of it or of the sets under it is sent or taken), or takes it along
    /// again as its parent (what the others changed meanwhile merged in).
    pub fn child(&self, ix: &mut Index, set: &str, with: bool) -> Result<(), String> {
        let mut st = self.state.lock_ok();
        let me = st.campus.clone();
        let top = st
            .links
            .keys()
            .find(|t| t.as_str() != set && under_top(ix, t, set))
            .cloned()
            .ok_or("set: a set under a synced set")?;
        let l = st.links.get_mut(&top).expect("found");
        l.turn += 1;
        l.sent_seq = None;
        if with {
            if l.out.remove(set) {
                unpark(ix, &top, &me, l);
            }
        } else {
            l.out.insert(set.to_owned());
        }
        self.save(&st);
        Ok(())
    }

    /// Whether set `id` may be moved under set `to` (`None`: to the top level) as far as
    /// the sync goes: a synced top-level set stays at the top level (stop its sync
    /// first), and a set inside a synced set's tree stays inside that tree (anywhere in
    /// it). A set from outside may go into a synced tree (it travels from then on), and a
    /// set not synced moves freely. Kept where it is: always.
    pub fn may_move(&self, ix: &Index, id: &str, to: Option<&str>) -> Result<(), String> {
        let Some(set) = ix.sets.get(id) else {
            return Ok(());
        };
        if set.parent.as_deref() == to {
            return Ok(());
        }
        let st = self.state.lock_ok();
        if to.is_some() && st.links.contains_key(id) {
            return Err(format!(
                "\"{}\" is synced with other campuses as a top-level set; it can't be moved \
                 under another set (stop its sync first)",
                set.name
            ));
        }
        for top in st.links.keys() {
            if top != id && under_top(ix, top, id) && !to.is_some_and(|p| under_top(ix, top, p)) {
                let top_name = ix.sets.get(top).map_or(top.as_str(), |t| t.name.as_str());
                return Err(format!(
                    "\"{}\" is part of the synced set \"{top_name}\"; it can only be moved \
                     inside it",
                    set.name
                ));
            }
        }
        Ok(())
    }

    /// What was just deleted here (`ids`: items, sets, entries, folders) is deleted for
    /// every campus: sent as a delete that travels, whatever this campus's own deletes
    /// do. What a campus does with it is that campus's choice
    /// ([`take_everywhere`](Self::take_everywhere)).
    pub fn everywhere(&self, ids: &[String]) {
        self.deleted_by(ids, "", true);
    }

    /// What was just deleted here (`ids`: items, sets, entries, folders) by `by` (as the
    /// trash's `by`; "" not known), for every campus when `everywhere`
    /// ([`everywhere`](Self::everywhere)). Kept for the next pass, which says it with the
    /// delete, in each synced set that agreed the thing with the other campuses only (one
    /// in no synced set: nothing to say). Called with the index held, so no pass sees the
    /// delete before this.
    pub fn deleted_by(&self, ids: &[String], by: &str, everywhere: bool) {
        let mut st = self.state.lock_ok();
        let at = now_ms();
        let mut any = false;
        for l in st.links.values_mut() {
            let mine: Vec<&String> = ids.iter().filter(|i| l.agreed(i)).collect();
            if mine.is_empty() {
                continue;
            }
            any = true;
            l.turn += 1;
            for id in mine {
                if !by.is_empty() {
                    l.del.insert(id.clone(), json!({"by": by, "at": at}));
                }
                if everywhere {
                    l.ev.insert(id.clone());
                }
            }
        }
        if any {
            self.save(&st);
        }
    }

    /// Whether a delete another campus made for every campus is taken in synced set
    /// `set` here (the thing into this campus's trash, unless it is used here) or
    /// refused (kept as this campus's own).
    pub fn take_everywhere(&self, set: &str, accept: bool) -> Result<(), String> {
        let mut st = self.state.lock_ok();
        let l = st.links.get_mut(set).ok_or("set: a synced set")?;
        l.turn += 1;
        l.refuse = !accept;
        self.save(&st);
        Ok(())
    }

    /// Takes again what this campus deleted in synced set `set` while deletes stayed
    /// local (`ids`), as the other campuses have it now. How many were.
    pub fn rejoin(&self, ix: &mut Index, set: &str, ids: &[String]) -> Result<usize, String> {
        let mut st = self.state.lock_ok();
        let me = st.campus.clone();
        let l = st.links.get_mut(set).ok_or("set: a synced set")?;
        let n = rejoin(ix, set, &me, l, ids);
        self.save(&st);
        Ok(n)
    }

    /// What this campus deleted in synced set `set` while deletes stayed local, and the
    /// others may still have: `[{"id", "what": "item"|"set"|"entry"|"folder"|"set_item",
    /// "name", "at", "by", "everywhere"}]` (a media item taken out of a set here only: with
    /// `"set"` and `"item"`, its id both). A thing is listed from the pass after its delete.
    pub fn left(&self, set: &str) -> Result<Vec<Value>, String> {
        let st = self.state.lock_ok();
        let l = st.links.get(set).ok_or("set: a synced set")?;
        Ok(l.left
            .iter()
            .map(|(id, k)| {
                let mut v = json!({"id": id, "what": k["what"], "name": k["name"], "at": k["at"]});
                // (Who deleted it, when known; a delete kept here is never for every
                // campus.)
                v["by"] = k["by"].clone();
                v["everywhere"] = json!(false);
                // (A media item taken out of a set here only: which set, which item.)
                if k["what"] == "set_item" {
                    v["set"] = k["set"].clone();
                    v["item"] = k["item"].clone();
                }
                v
            })
            .collect())
    }

    /// What sync deleted here in synced set `set`, another campus's delete taken in, the
    /// newest last (at most [`DELETED_KEPT`]): `[{"id", "what":
    /// "item"|"set"|"entry"|"folder", "name", "at", "by", "campus", "everywhere"}]` (`at`:
    /// when that campus deleted it, as it said, else when it came here; `by`: who deleted
    /// it there, `null` when not said; `campus`: that campus's id).
    pub fn deleted_here(&self, set: &str) -> Result<Vec<Value>, String> {
        let st = self.state.lock_ok();
        let l = st.links.get(set).ok_or("set: a synced set")?;
        Ok(l.deleted.iter().cloned().collect())
    }

    /// How set `set` is synced, if it is.
    pub fn mode(&self, set: &str) -> Option<Mode> {
        self.state.lock_ok().links.get(set).map(|l| l.mode)
    }

    /// What stays here that other campuses no longer have, for the index to answer with
    /// (kept there after a change made through this, as a step keeps it).
    pub fn tell_gone(&self, ix: &mut Index) {
        let st = self.state.lock_ok();
        ix.far_gone = far_gone(&st);
        ix.campus_names = campus_names(&st);
    }

    /// The campuses that no longer have item, set or entry `id`, deletes staying local
    /// (`[{"campus", "name", "at", "by", "everywhere", "kept"}]`: since when, who deleted
    /// it there, whether for every campus, why it is kept here); `None`: every campus has
    /// it.
    pub fn gone_at(&self, id: &str) -> Option<Value> {
        let st = self.state.lock_ok();
        st.links.values().find_map(|l| l.gone_at(id))
    }

    /// Whether the bytes `sha` of item `id`, not here, can no longer come: not in the
    /// place, and every other campus has let the item go.
    pub fn unavailable(&self, id: &str, sha: &str) -> bool {
        let st = self.state.lock_ok();
        st.links.values().any(|l| l.unavailable(id, sha))
    }

    /// The synced sets with their state: `{"campus", "name", "index_in_hours", "folder",
    /// "on_demand", "place" (whether there is one), "sets":
    /// [{"set", "mode", "last_pass", "campuses": [{"id", "name", "last_seen",
    /// "last_news"}], "fetching", "failed", "needs_choice"}]}`. `last_pass`: when this
    /// campus last finished a pass of the set without an error (Unix ms, this campus's
    /// clock; `null` until the first since the library started). `last_seen`: when that
    /// campus was last at the place, by its own clock, as it writes it at most every
    /// [`SEEN_EVERY`] (`null` until read). `last_news`: when something new from that
    /// campus was last read here (this campus's clock). Per set too: `passes`, how many
    /// passes of it finished without an error since the library started; `to_send`,
    /// whether something made here may not have been sent yet (until a pass sends it),
    /// and `pending`, about how many changes ([`status_at`](Self::status_at)).
    pub fn status(&self) -> Value {
        self.status_of(None)
    }

    /// [`status`](Self::status) with the library's change number now ([`Index::seq`]):
    /// `pending` then counts the library's changes since the set's last pass too (an
    /// upper bound: a change outside the set counts as well), and the sync's own waiting
    /// (deletes for every campus, notes, this campus's name to say again); `to_send` is
    /// `pending > 0`. A pass that took in another campus's changes leaves `to_send` true
    /// until the next one (what the merge made may have to go back).
    pub fn status_at(&self, seq: u64) -> Value {
        self.status_of(Some(seq))
    }

    fn status_of(&self, seq: Option<u64>) -> Value {
        let st = self.state.lock_ok();
        let sets: Vec<Value> = st
            .links
            .iter()
            .map(|(id, l)| {
                let campuses: Vec<Value> = l
                    .far
                    .iter()
                    .map(|(c, a)| {
                        json!({"id": c, "name": a["name"],
                            "last_seen": l.seen.get(c).and_then(|(s, _)| *s),
                            "last_news": l.news.get(c)})
                    })
                    .collect();
                let unavailable = l
                    .fetch
                    .iter()
                    .filter(|(i, f)| l.unavailable(i, &f.sha256))
                    .count();
                let pending = pending(l, seq);
                json!({"set": id, "mode": l.mode.name(), "last_pass": l.last_pass,
                    "passes": l.passes, "to_send": pending > 0, "pending": pending,
                    "campuses": campuses,
                    "fetching": l.fetch.len() - unavailable,
                    "failed": l.fetch.values().filter(|f| !f.why.is_empty()).count(),
                    "needs_choice": l.choices.keys().collect::<Vec<_>>(),
                    "deletes": if l.local { "local" } else { "travel" },
                    "everywhere": if l.refuse { "refuse" } else { "accept" },
                    "left": l.left.len(), "gone_elsewhere": l.gone.len(),
                    "unavailable": unavailable, "out": l.out})
            })
            .collect();
        json!({"campus": st.campus, "name": st.name, "index_in_hours": st.index_in_hours,
            "folder": st.folder, "on_demand": st.on_demand,
            "place": self.place.lock_ok().is_some() || !st.folder.is_empty(),
            "sets": sets})
    }

    /// Item `id`'s state here as sync sees it: `fetching {"why"?}` while its bytes come,
    /// `needs_choice` when another campus's version waits; `None`: nothing to say (the
    /// item says `local` or `not_local` itself).
    /// Whether item `id`'s new bytes are still on their way in (its file here is still
    /// the one before, its SHA-256 in the index already the new one's).
    pub fn bytes_pending(&self, id: &str) -> bool {
        self.state
            .lock_ok()
            .links
            .values()
            .any(|l| l.fetch.contains_key(id))
    }

    pub fn item_state(&self, id: &str) -> Option<Value> {
        let st = self.state.lock_ok();
        for l in st.links.values() {
            if l.choices.contains_key(id) {
                return Some(json!({"state": "needs_choice"}));
            }
            if let Some(f) = l.fetch.get(id) {
                if l.unavailable(id, &f.sha256) {
                    return Some(json!({"state": "not_local", "unavailable": true}));
                }
                return Some(if f.why.is_empty() {
                    json!({"state": "fetching"})
                } else {
                    json!({"state": "failed", "why": f.why})
                });
            }
        }
        None
    }

    /// The other campus's version of item `id` waiting for a choice, if any.
    pub fn choice(&self, id: &str) -> Option<Value> {
        let st = self.state.lock_ok();
        st.links.values().find_map(|l| l.choices.get(id).cloned())
    }

    /// Settles item `id`'s choice: `theirs` takes the other campus's version, else this
    /// campus's stays. Either is sent on as the item's state from now on, and settles a
    /// choice waiting at the other campus. Two campuses choosing otherwise at once (each
    /// its own, or each the other's): the choice of the campus with the lower id holds at
    /// both, told `chosen` with `"by"` where it replaces this campus's.
    pub fn choose(&self, ix: &mut Index, id: &str, theirs: bool) -> Result<(), String> {
        let mut st = self.state.lock_ok();
        let Some((top, c)) = st
            .links
            .iter()
            .find_map(|(t, l)| Some((t.clone(), l.choices.get(id)?.clone())))
        else {
            return Err("nothing to choose for that item".into());
        };
        let l = st.links.get_mut(&top).expect("found");
        l.turn += 1;
        l.choices.remove(id);
        let mine = ix.items.get(id).map(|e| hash(&item_json(e)));
        let other = hash(&c["now"]);
        if theirs {
            put_item(ix, l, id, &c);
            // (Sent on as made against this campus's version.)
            match &mine {
                Some(h) => l.base.insert(id.to_owned(), h.clone()),
                None => l.base.remove(id),
            };
            let kept = ix.items.get(id).map(|e| hash(&item_json(e)));
            if let (Some(h), Some(k)) = (mine, kept) {
                l.chose
                    .insert(id.to_owned(), json!({"kept": k, "other": h}));
            }
        } else {
            // (Sent on as made against theirs.)
            l.base.insert(id.to_owned(), other.clone());
            if let Some(h) = mine {
                l.chose
                    .insert(id.to_owned(), json!({"kept": h, "other": other}));
            }
        }
        ix.tell("chosen", id, Some(json!({"theirs": theirs})));
        // (Kept by the caller once the index is: [`SetSync::save_state`].)
        Ok(())
    }

    /// The sync's state written (after the index it goes with).
    pub fn save_state(&self) {
        self.save(&self.state.lock_ok());
    }

    /// `holder`'s pins: `how` `set` (all of them, as given), `add` or `remove`, items `ids`,
    /// sets `sets` (a pinned set's items and the sets under it) and, per set, kinds of
    /// entry `kinds` (the content of every entry of those kinds in the set and the sets
    /// under it, not the sets' media items; `remove` with no kinds for a set: all of that
    /// set's). The holder's count of pins then.
    pub fn pins(
        &self,
        ix: &Index,
        holder: &str,
        how: &str,
        ids: &[String],
        sets: &[String],
        kinds: &BTreeMap<String, Vec<String>>,
    ) -> Result<usize, String> {
        if holder.is_empty() || holder.len() > 128 {
            return Err("holder: a name of up to 128 characters".into());
        }
        let kind_ok = |k: &str| {
            !k.is_empty()
                && k.len() <= index::MAX_SET_ENTRY_KIND
                && k.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        if let Some(k) = kinds.values().flatten().find(|k| !kind_ok(k.as_str())) {
            return Err(format!(
                "kinds: {k:?}: an entry's kind, 1 to {} of a-z, 0-9 and -",
                index::MAX_SET_ENTRY_KIND
            ));
        }
        let mut st = self.state.lock_ok();
        if !st.pins.contains_key(holder) && st.pins.len() >= MAX_PIN_HOLDERS && how != "remove" {
            return Err(format!("at most {MAX_PIN_HOLDERS} holders pin"));
        }
        let mut p = st.pins.get(holder).cloned().unwrap_or_default();
        let ids = ids.iter().map(|i| ix.resolve(i).to_owned());
        match how {
            "set" => {
                p.ids = ids.collect();
                p.sets = sets.iter().cloned().collect();
                p.kinds = kinds
                    .iter()
                    .map(|(s, k)| (s.clone(), k.iter().cloned().collect()))
                    .collect();
            }
            "add" => {
                p.ids.extend(ids);
                p.sets.extend(sets.iter().cloned());
                for (s, k) in kinds {
                    p.kinds
                        .entry(s.clone())
                        .or_default()
                        .extend(k.iter().cloned());
                }
            }
            "remove" => {
                for i in ids {
                    p.ids.remove(&i);
                }
                for s in sets {
                    p.sets.remove(s);
                }
                for (s, k) in kinds {
                    if k.is_empty() {
                        p.kinds.remove(s);
                    } else if let Some(have) = p.kinds.get_mut(s) {
                        for x in k {
                            have.remove(x);
                        }
                    }
                }
            }
            _ => return Err("how: set, add or remove".into()),
        }
        p.kinds.retain(|_, k| !k.is_empty());
        let n = p.count();
        if n > MAX_PINS {
            return Err(format!("at most {MAX_PINS} pins a holder"));
        }
        if n == 0 {
            st.pins.remove(holder);
        } else {
            st.pins.insert(holder.to_owned(), p);
        }
        settle_fetches(ix, &mut st);
        self.save(&st);
        Ok(n)
    }

    /// `holder`'s pins: `{"count", "ids", "sets", "kinds": {SET: [kinds]}}` (none: all
    /// empty).
    pub fn pinned(&self, holder: &str) -> Value {
        let st = self.state.lock_ok();
        let p = st.pins.get(holder).cloned().unwrap_or_default();
        json!({"count": p.count(), "ids": p.ids, "sets": p.sets, "kinds": p.kinds})
    }

    /// Items `ids` fetched now (those here only as entries). How many are on their way.
    pub fn fetch(&self, ix: &Index, ids: &[String]) -> usize {
        let mut st = self.state.lock_ok();
        for id in ids {
            let id = ix.resolve(id);
            if ix.items.get(id).is_some_and(|e| e.away) && st.wanted.len() < MAX_PINS {
                st.wanted.insert(id.to_owned());
            }
        }
        settle_fetches(ix, &mut st);
        self.save(&st);
        ids.iter()
            .filter(|i| {
                st.links
                    .values()
                    .any(|l| l.fetch.contains_key(ix.resolve(i)))
            })
            .count()
    }

    /// Files of synced items let go of here when asked (on-demand only): items `ids` and
    /// the items of set `set` (a synced set or a set under one); neither given, every
    /// synced item. Each stays listed, `away`, fetched again when pinned or asked for.
    /// Never one pinned, asked for or held in use, one the place isn't known to have, one
    /// whose bytes are on their way in, nor one on a share the library may not write to;
    /// one used lately goes too. `{"files", "bytes", "kept"}` (`kept`: of those asked
    /// for, how many still have their file here).
    pub fn let_go_here(
        &self,
        ix: &mut Index,
        ids: &[String],
        set: Option<&str>,
    ) -> Result<Value, String> {
        let st = self.state.lock_ok();
        if !st.on_demand {
            return Err("the library keeps a full copy".into());
        }
        let mut scope: BTreeSet<String> = ids
            .iter()
            .map(|i| ix.resolve(i).to_owned())
            .filter(|i| ix.items.contains_key(i))
            .collect();
        if let Some(set) = set {
            if !st.links.keys().any(|t| under_top(ix, t, set)) {
                return Err("set: a synced set or a set under one".into());
            }
            scope.extend(link_items(ix, &descendants(ix, set)));
        } else if ids.is_empty() {
            for top in st.links.keys() {
                scope.extend(link_items(ix, &descendants(ix, top)));
            }
        }
        let cands = let_go_candidates(ix, &st, Some(&scope), true).unwrap_or_default();
        let (files, bytes) = let_go_of(ix, cands, &|| false);
        let kept = scope
            .iter()
            .filter(|i| ix.items.get(*i).is_some_and(|e| !e.away))
            .count();
        Ok(json!({"files": files, "bytes": bytes, "kept": kept}))
    }

    /// The synced items here: `{"on_demand", "synced", "local", "not_local", "pinned"}`
    /// ("3 of 40 not on this box").
    pub fn space(&self, ix: &Index) -> Value {
        let st = self.state.lock_ok();
        let mut synced = BTreeSet::new();
        for top in st.links.keys() {
            synced.extend(link_items(ix, &descendants(ix, top)));
        }
        let away = synced
            .iter()
            .filter(|i| ix.items.get(*i).is_some_and(|e| e.away))
            .count();
        let pinned = kept_ids(ix, &st).map_or(synced.len(), |k| k.intersection(&synced).count());
        json!({"on_demand": st.on_demand, "synced": synced.len(), "local": synced.len() - away,
            "not_local": away, "pinned": pinned})
    }

    /// The synced sets in the place: `[{"set", "name", "campuses": [{"id", "name",
    /// "here"?: true}]}]` (to choose one to take). A campus's `name` is `null` until it
    /// has said it; this campus is the one `here`.
    pub fn in_place(&self) -> io::Result<Vec<Value>> {
        self.asked.store(
            idn_common::epoch::secs(),
            std::sync::atomic::Ordering::Relaxed,
        );
        let Some(p) = self.place() else {
            return Ok(Vec::new());
        };
        // (What the campuses of a set synced here say of themselves is known already:
        // read from the place only for the others.)
        let (me, my_name, known) = {
            let st = self.state.lock_ok();
            let known: BTreeMap<String, BTreeMap<String, Value>> = st
                .links
                .iter()
                .map(|(t, l)| {
                    let far = l
                        .far
                        .iter()
                        .map(|(c, a)| (c.clone(), json!({"name": a["name"], "set": a["set"]})));
                    (t.clone(), far.collect::<BTreeMap<_, _>>())
                })
                .collect();
            (st.campus.clone(), st.name.clone(), known)
        };
        let mut out = Vec::new();
        for set in p.list("")? {
            let campuses = p.list(&format!("{set}/c"))?;
            let far = known.get(&set);
            let mut name = Value::Null;
            let mut list = Vec::new();
            for c in &campuses {
                let here = *c == me;
                let had = if here {
                    None
                } else {
                    far.and_then(|f| f.get(c))
                };
                // (This campus's own: read only for the set's name, when no other gave it.)
                let read = if had.is_none() && (!here || name.is_null()) {
                    p.get(&format!("{set}/c/{c}/about"))?
                        .and_then(|b| decode(&b))
                } else {
                    None
                };
                let about = had.or(read.as_ref());
                if name.is_null()
                    && let Some(a) = about
                {
                    name = a["set"].clone();
                }
                let mut e =
                    json!({"id": c, "name": about.map_or(Value::Null, |a| a["name"].clone())});
                if here {
                    e["name"] = json!(my_name);
                    e["here"] = json!(true);
                }
                list.push(e);
            }
            if !list.is_empty() {
                out.push(json!({"set": set, "name": name, "campuses": list}));
            }
        }
        Ok(out)
    }

    /// A copy of this library (its folder restored or copied at another campus, its sync
    /// state with it) sending under the same campus id: a batch in this campus's folder
    /// numbered past what this library wrote there. This library then takes a new campus
    /// id and reads the other copy's batches as another campus's, from where the two parted
    /// (so neither skips the other's changes, nor writes over its batches).
    fn part_from_a_copy(&self, place: &dyn Place) -> io::Result<()> {
        let (campus, tops): (String, Vec<(String, u64)>) = {
            let st = self.state.lock_ok();
            let tops = st
                .links
                .iter()
                .filter(|(_, l)| l.mode.sends())
                .map(|(t, l)| (t.clone(), l.next))
                .collect();
            (st.campus.clone(), tops)
        };
        for (top, next) in tops {
            let theirs = place
                .list(&format!("{top}/c/{campus}"))?
                .iter()
                .filter_map(|x| x.parse::<u64>().ok())
                .any(|n| n >= next);
            if !theirs {
                continue;
            }
            let mut st = self.state.lock_ok();
            let fresh = index::new_id();
            idn_open_protocol::log::log(&format!(
                "library: sync: another copy of this library sends as campus {campus} \
                 (restored or copied from it): this one goes on as campus {fresh}"
            ));
            for l in st.links.values_mut() {
                match l.next.checked_sub(1) {
                    Some(last) => l.read.insert(campus.clone(), last),
                    None => l.read.remove(&campus),
                };
                l.next = 0;
                l.told.clear();
            }
            st.campus = fresh;
            self.save(&st);
            return Ok(());
        }
        Ok(())
    }

    /// One round of the index's changes: what changed here sent, what the other campuses
    /// sent taken in (`done` called with the index held when something was). Whether
    /// anything was taken in.
    pub fn step(&self, index: &Mutex<Index>, done: &dyn Fn(&Index)) -> io::Result<bool> {
        let Some(place) = self.place() else {
            return Ok(false);
        };
        let _one = self.stepping.lock_ok();
        if self.state.lock_ok().index_in_hours && !place.in_hours() {
            return Ok(false);
        }
        self.part_from_a_copy(place.as_ref())?;
        // What changed here, worked out with the index held; sent without it. (A campus
        // that only takes still says what it holds in use: a delete at the campus that
        // publishes warns about it.)
        // (The library's changes up to here are sent by this pass: one made from now on
        // is said to be pending until the next.)
        let sent_seq = index.lock_ok().seq();
        let outs: Vec<(String, Out)> = {
            let ix = index.lock_ok();
            let st = self.state.lock_ok();
            st.links
                .iter()
                .map(|(t, l)| {
                    let out = outgoing(&ix, t, l, &st);
                    let out = if l.mode.sends() {
                        out
                    } else {
                        Out {
                            about: out.about,
                            said: out.said,
                            ..Out::default()
                        }
                    };
                    (t.clone(), out)
                })
                .collect()
        };
        let sent_tops: BTreeSet<String> = outs.iter().map(|(t, _)| t.clone()).collect();
        let campus = self.state.lock_ok().campus.clone();
        let mut dirty = false;
        for (top, out) in outs {
            let next = self.state.lock_ok().links.get(&top).map_or(0, |l| l.next);
            let mut n = next;
            if !out.records.is_empty() {
                // (Never a number already there: a send cut short, or a state kept from
                // before, would write over a batch other campuses have read and passed.)
                let dir = format!("{top}/c/{campus}");
                if let Some(t) = place
                    .list(&dir)?
                    .iter()
                    .filter_map(|x| x.parse::<u64>().ok())
                    .max()
                {
                    n = n.max(t + 1);
                }
            }
            for chunk in batches(&out.records) {
                place.put(&batch_path(&top, &campus, n), &encode(&Value::from(chunk)))?;
                n += 1;
                // (Kept at once: a failure further on leaves the number taken.)
                if let Some(l) = self.state.lock_ok().links.get_mut(&top) {
                    l.next = n;
                }
            }
            if let Some((_, about)) = &out.about {
                place.put(&format!("{top}/c/{campus}/about"), &encode(about))?;
            }
            let told = out.about.is_some();
            let moved = !out.sets.is_empty() || !out.left.is_empty();
            let mut st = self.state.lock_ok();
            if let Some(l) = st.links.get_mut(&top) {
                l.next = n;
                for (id, h) in out.base {
                    // (Changed again here since its choice: no longer the choice.)
                    if l.chose
                        .get(&id)
                        .is_some_and(|c| h.as_deref() != c["kept"].as_str())
                    {
                        l.chose.remove(&id);
                    }
                    match h {
                        Some(h) => l.base.insert(id, h),
                        None => l.base.remove(&id),
                    };
                }
                for (id, j) in out.sets {
                    match j {
                        Some(j) => {
                            remember(l, &id, &j);
                            l.sets.insert(id, j);
                        }
                        None => {
                            l.sets.remove(&id);
                            l.hist.remove(&id);
                        }
                    };
                }
                if let Some((h, _)) = out.about {
                    l.told = h;
                }
                l.notes.drain(..out.notes.min(l.notes.len()));
                if moved || !l.ev.is_empty() {
                    l.turn += 1;
                }
                // (What was deleted for every campus, and by whom, has been said: what
                // this pass saw only, not a delete made while it sent.)
                for id in &out.said {
                    l.ev.remove(id);
                    l.del.remove(id);
                }
                l.answered.extend(out.answered);
                for (id, kept, as_was) in out.left {
                    l.gone.remove(&id);
                    if let Some(r) = as_was {
                        l.parked.insert(id.clone(), json!({"from": "", "r": r}));
                    }
                    l.left.insert(id, kept);
                }
                dirty |= n != next || told || moved;
            }
        }
        // What the other campuses sent, read without the index held (by a campus that
        // only publishes, only what they hold in use).
        let tops: Vec<(String, BTreeMap<String, u64>, bool)> = self
            .state
            .lock_ok()
            .links
            .iter()
            .map(|(t, l)| (t.clone(), l.read.clone(), l.mode.takes()))
            .collect();
        // Each campus's `seen` (when it was last here) read, and this campus's written, at
        // most every [`SEEN_EVERY`].
        let now = now_ms();
        let due = |at: u64| now.saturating_sub(at) >= SEEN_EVERY.as_millis() as u64;
        let (seen_at, put_seen) = {
            let st = self.state.lock_ok();
            let at: BTreeMap<String, BTreeMap<String, u64>> = st
                .links
                .iter()
                .map(|(t, l)| {
                    let at = l.seen.iter().map(|(c, (_, at))| (c.clone(), *at));
                    (t.clone(), at.collect::<BTreeMap<_, _>>())
                })
                .collect();
            let put: BTreeSet<String> = st
                .links
                .iter()
                .filter(|(_, l)| due(l.seen_put))
                .map(|(t, _)| t.clone())
                .collect();
            (at, put)
        };
        let mut came: Vec<(String, Incoming)> = Vec::new();
        for (top, read, takes) in tops {
            let mut inc = Incoming::default();
            for c in place.list(&format!("{top}/c"))? {
                if c == campus {
                    continue;
                }
                let dir = format!("{top}/c/{c}");
                if seen_at
                    .get(&top)
                    .and_then(|s| s.get(&c))
                    .is_none_or(|at| due(*at))
                {
                    let seen = place
                        .get(&format!("{dir}/seen"))?
                        .and_then(|b| std::str::from_utf8(&b).ok()?.trim().parse::<u64>().ok());
                    inc.seen.push((c.clone(), seen));
                }
                if !takes {
                    let about = place.get(&format!("{dir}/about"))?.and_then(|b| decode(&b));
                    inc.campuses.push((c, VecDeque::new(), None, about));
                    continue;
                }
                let after = read.get(&c).copied();
                let mut nums: Vec<u64> = place
                    .list(&dir)?
                    .iter()
                    .filter_map(|n| n.parse::<u64>().ok())
                    .filter(|n| after.is_none_or(|a| *n > a))
                    .collect();
                nums.sort_unstable();
                let mut whole = Whole::default();
                let mut last = after;
                for n in nums {
                    // (Batches are written whole: one missing is one not there yet.)
                    let Some(b) = place.get(&format!("{dir}/{n:012}"))? else {
                        break;
                    };
                    let Some(Value::Array(rs)) = decode(&b) else {
                        idn_open_protocol::log::log(&format!(
                            "library: sync: {dir}/{n:012} can't be read: left out"
                        ));
                        // (What was half here can no longer be finished.)
                        whole.open = None;
                        whole.batch(Vec::new());
                        last = Some(n);
                        continue;
                    };
                    if whole.batch(rs) {
                        last = Some(n);
                    }
                }
                let recs = whole.recs;
                let about = place.get(&format!("{dir}/about"))?.and_then(|b| decode(&b));
                inc.campuses.push((c, recs, last, about));
            }
            if put_seen.contains(&top) {
                place.put(
                    &format!("{top}/c/{campus}/seen"),
                    now_ms().to_string().as_bytes(),
                )?;
                inc.seen_put = true;
            }
            came.push((top, inc));
        }
        let passed: Vec<String> = came.iter().map(|(t, _)| t.clone()).collect();
        let mut ix = index.lock_ok();
        let mut st = self.state.lock_ok();
        let mut changed = false;
        let at = now_ms();
        for (top, mut inc) in came {
            let Some(l) = st.links.get_mut(&top) else {
                continue;
            };
            // (Kept in memory only: an idle pass writes nothing.)
            for (c, seen) in inc.seen.drain(..) {
                l.seen.insert(c, (seen, now));
            }
            if inc.seen_put {
                l.seen_put = now;
            }
            // (Kept again only when something came or a campus said something new: when
            // is noted per campus.)
            for (c, recs, last, about) in &inc.campuses {
                let new = !recs.is_empty()
                    || (last.is_some() && l.read.get(c) != last.as_ref())
                    || about.as_ref().is_some_and(|a| l.far.get(c) != Some(a));
                if new {
                    l.news.insert(c.clone(), at);
                    dirty = true;
                }
            }
            // An item this campus left, put back from the trash: taken again.
            let back: Vec<String> = l
                .left
                .iter()
                .filter(|(id, k)| k["what"] == "item" && ix.items.contains_key(*id))
                .map(|(id, _)| id.clone())
                .collect();
            if !back.is_empty() {
                rejoin(&mut ix, &top, &campus, l, &back);
                changed = true;
                dirty = true;
            }
            // A media item taken out of a set here only, put into the set again here or
            // no longer in the set as agreed (the set gone too): nothing to keep of it.
            let n = l.left.len();
            let agreed = &l.sets;
            l.left.retain(|_, k| {
                if k["what"] != "set_item" {
                    return true;
                }
                let (Some(s), Some(i)) = (k["set"].as_str(), k["item"].as_str()) else {
                    return false;
                };
                let here = ix
                    .sets
                    .get(s)
                    .is_some_and(|set| !set.items.iter().any(|x| ix.resolve(x) == i));
                here && agreed
                    .get(s)
                    .is_some_and(|a| strs(&a["items"]).iter().any(|x| x == i))
            });
            if l.left.len() != n {
                l.turn += 1;
                dirty = true;
            }
            changed |= take_in(&mut ix, &top, &campus, l, inc);
            // (Two campuses moved a set at once, each under another parent: listed only
            // under the parent its merge gave it.)
            changed |= one_parent(&mut ix, &top, l);
        }
        if changed || dirty {
            // Marks other campuses hold: a delete here warns about them.
            ix.far_marks = far_marks(&st);
            ix.far_gone = far_gone(&st);
            ix.campus_names = campus_names(&st);
        } else if ix.campus_names.is_empty() {
            // (The first pass after a start: what the state kept is told to the index,
            // also when nothing changed.)
            ix.far_marks = far_marks(&st);
            ix.far_gone = far_gone(&st);
            ix.campus_names = campus_names(&st);
        }
        dirty |= settle_fetches(&ix, &mut st);
        for t in &passed {
            if let Some(l) = st.links.get_mut(t) {
                l.last_pass = Some(at);
                l.passes += 1;
                if sent_tops.contains(t) {
                    l.sent_seq = Some(sent_seq);
                }
            }
        }
        drop(st);
        // (The index first: the sync's state never says more was agreed than the index
        // holds, or a stop between the two would send the older versions on as new.)
        if changed {
            done(&ix);
        }
        if dirty {
            self.save(&self.state.lock_ok());
        }
        Ok(changed)
    }

    /// One round of the files: this campus's files the place hasn't got sent, the files
    /// of items here only as entries fetched (each checked by its SHA-256). Whether any
    /// file came.
    pub fn files_step(&self, index: &Mutex<Index>, done: &dyn Fn(&Index)) -> io::Result<bool> {
        let Some(place) = self.place() else {
            return Ok(false);
        };
        let _one = self.moving.lock_ok();
        if !place.in_hours() {
            return Ok(false);
        }
        // Sent: files of synced items not in the place yet.
        let ups: Vec<(String, String, PathBuf)> = {
            let ix = index.lock_ok();
            let st = self.state.lock_ok();
            let mut ups = Vec::new();
            for (top, l) in st.links.iter().filter(|(_, l)| l.mode.sends()) {
                let wants: BTreeSet<&str> = l
                    .far
                    .values()
                    .flat_map(|a| a["wants"].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .collect();
                for id in link_items(&ix, &descendants(&ix, top)) {
                    let Some(e) = ix.items.get(&id) else { continue };
                    let Some(sha) = &e.sha256 else { continue };
                    if e.away || l.files.contains(sha) || l.fetch.contains_key(&id) {
                        continue;
                    }
                    // (Over the size limit: sent only once another campus asks for it.)
                    if ix.too_big_to_sync(e.size) && !wants.contains(sha.as_str()) {
                        continue;
                    }
                    if let Some(f) = ix.full(&e.path) {
                        ups.push((top.clone(), sha.clone(), f));
                    }
                }
            }
            ups
        };
        let mut dirty = false;
        // (One file that fails doesn't hold up the others: the first failure is answered
        // once every file was tried.)
        let mut failed: Option<io::Error> = None;
        let stopping = || self.stopping.load(std::sync::atomic::Ordering::Relaxed);
        for (top, sha, file) in ups {
            if stopping() {
                break;
            }
            let path = format!("{top}/f/{sha}");
            let sent = place.exists(&path).and_then(|there| {
                if there {
                    Ok(())
                } else {
                    place.upload(&file, &path)
                }
            });
            if let Err(e) = sent {
                failed.get_or_insert(e);
                continue;
            }
            if let Some(l) = self.state.lock_ok().links.get_mut(&top) {
                l.files.insert(sha);
            }
            dirty = true;
        }
        // Fetched: one at a time, checked, then put in place with the index held.
        let downs: Vec<(String, String, String)> = {
            let st = self.state.lock_ok();
            st.links
                .iter()
                .flat_map(|(t, l)| {
                    l.fetch
                        .iter()
                        .map(|(id, f)| (t.clone(), id.clone(), f.sha256.clone()))
                })
                .collect()
        };
        let mut came = false;
        for (top, id, sha) in downs {
            if stopping() {
                break;
            }
            let path = format!("{top}/f/{sha}");
            // (Not sent yet by the campus that has it: asked for, and tried again later.)
            let there = place.exists(&path);
            if let Ok(&there) = there.as_ref()
                && let Some(l) = self.state.lock_ok().links.get_mut(&top)
            {
                dirty |= if there {
                    l.missing.remove(&sha)
                } else {
                    l.missing.insert(sha.clone())
                };
            }
            match there {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    failed.get_or_insert(e);
                    continue;
                }
            }
            let (need, kind) = index
                .lock_ok()
                .items
                .get(&id)
                .map_or((0, String::new()), |e| (e.size, e.kind.clone()));
            if !self.room(index, need) {
                if let Some(f) = self
                    .state
                    .lock_ok()
                    .links
                    .get_mut(&top)
                    .and_then(|l| l.fetch.get_mut(&id))
                {
                    f.why = "no room on the library's disk".into();
                }
                dirty = true;
                continue;
            }
            std::fs::create_dir_all(&self.incoming)?;
            let part = self.incoming.join(format!("{sha}.part"));
            let got = place
                .download(&path, &part)
                .and_then(|()| index::sha256_of(&part, 0));
            let why = match got {
                Ok(s) if s == sha => None,
                Ok(_) => Some("its bytes didn't match its SHA-256".to_owned()),
                Err(e) => Some(e.to_string()),
            };
            // (A font's names read from the file it fetched, before the index is held.)
            let font = if why.is_none() {
                crate::filekinds::names_if_font(&kind, &part)
            } else {
                None
            };
            let mut ix = index.lock_ok();
            let mut st = self.state.lock_ok();
            let Some(l) = st.links.get_mut(&top) else {
                continue;
            };
            if let Some(why) = why {
                let _ = std::fs::remove_file(&part);
                if let Some(f) = l.fetch.get_mut(&id) {
                    f.why = why;
                }
                dirty = true;
                continue;
            }
            match place_file(&mut ix, &id, &sha, &part, font) {
                Ok(true) => {
                    // (It came from the place: there to fetch again if let go of.)
                    l.files.insert(sha.clone());
                    l.fetch.remove(&id);
                    st.wanted.remove(&id);
                    came = true;
                }
                // (The item changed meanwhile: its new bytes are fetched instead.)
                Ok(false) => {
                    let _ = std::fs::remove_file(&part);
                    if l.fetch.get(&id).is_some_and(|f| f.sha256 == sha) {
                        l.fetch.remove(&id);
                    }
                }
                // (Fetched whole again at the next try: not kept meanwhile.)
                Err(e) => {
                    let _ = std::fs::remove_file(&part);
                    if let Some(f) = l.fetch.get_mut(&id) {
                        f.why = e;
                    }
                }
            }
            dirty = true;
            drop(st);
            if came {
                done(&ix);
            }
        }
        if dirty {
            self.save(&self.state.lock_ok());
        }
        match failed {
            Some(e) if !came => Err(e),
            _ => Ok(came),
        }
    }

    /// Whether the place's sets were asked for within [`LOOKING_FOR`] (a campus choosing
    /// a set to take needs its place before it syncs any).
    pub fn looking(&self) -> bool {
        let at = self.asked.load(std::sync::atomic::Ordering::Relaxed);
        at > 0 && idn_common::epoch::secs().saturating_sub(at) < LOOKING_FOR.as_secs()
    }

    /// Whether this library has a place to sync through now.
    pub fn has_place(&self) -> bool {
        self.place().is_some()
    }

    /// The library is closing: file transfers stop after the one under way (a folder
    /// place's, and one whose place can cancel, within it).
    pub fn stop(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(p) = self.place() {
            p.cancel();
        }
    }
}

/// About how many changes made here link `l` has not sent yet ([`SetSync::status_at`]):
/// with the library's change number `seq` now, its changes since the set's last pass
/// too. 0: nothing to send.
fn pending(l: &Link, seq: Option<u64>) -> u64 {
    let mut n = 0;
    if l.mode.sends() {
        n += (l.notes.len() + l.ev.len()) as u64;
        if let (Some(sent), Some(now)) = (l.sent_seq, seq) {
            n += now.saturating_sub(sent);
        }
    }
    // (No pass yet since the start or the link's change, or this campus's name to say
    // again.)
    if l.sent_seq.is_none() || l.told.is_empty() {
        n += 1;
    }
    n
}

/// The items kept here on-demand ([`asked_ids`]). `None`: not on-demand, every item kept.
fn kept_ids(ix: &Index, st: &State) -> Option<BTreeSet<String>> {
    st.on_demand.then(|| asked_ids(ix, st))
}

/// The items pinned (items, the items of pinned sets and the sets under them, and the
/// content of their entries of the kinds pinned in a set) and asked for, with their
/// attachments: fetched whatever their size.
fn asked_ids(ix: &Index, st: &State) -> BTreeSet<String> {
    let mut k: BTreeSet<String> = st.wanted.clone();
    for p in st.pins.values() {
        k.extend(p.ids.iter().map(|i| ix.resolve(i).to_owned()));
        for s in &p.sets {
            k.extend(link_items(ix, &descendants(ix, s)));
        }
        for (s, kinds) in &p.kinds {
            k.extend(entry_items(ix, &descendants(ix, s), kinds));
        }
    }
    let att: Vec<String> = k
        .iter()
        .flat_map(|i| ix.attachments_of(i).into_iter().map(|(a, _)| a))
        .collect();
    k.extend(att);
    k
}

/// The items that are the content of the entries of kinds `kinds` in sets `sets` (through
/// their aliases), never the sets' media items.
fn entry_items(ix: &Index, sets: &[String], kinds: &BTreeSet<String>) -> BTreeSet<String> {
    sets.iter()
        .filter_map(|s| ix.sets.get(s))
        .flat_map(|set| set.entries.values())
        .filter(|e| kinds.contains(&e.kind))
        .filter_map(|e| e.item.as_deref())
        .map(|i| ix.resolve(i).to_owned())
        .collect()
}

/// On-demand, files of synced items let go of until `enough` (each still listed, `away`,
/// fetched again when pinned or asked for): never one pinned, asked for or held in use
/// (here or at another campus), nor one used within the trash's days, nor one the place
/// isn't known to have (sent from here or fetched from it: one no campus sent can't come
/// back), nor one on an indexed share the library may not write to; the least recently
/// used first. How many.
fn let_go(ix: &mut Index, st: &State, enough: &dyn Fn() -> bool) -> usize {
    let Some(cands) = let_go_candidates(ix, st, None, false) else {
        return 0;
    };
    let_go_of(ix, cands, enough).0
}

/// The synced items whose files [`let_go`] may let go of, the least recently used first;
/// only those in `scope` when given. `asked` (a let-go asked for, not room made): one
/// used within the trash's days goes too, one whose bytes are on their way in doesn't.
/// `None`: not on-demand.
fn let_go_candidates(
    ix: &Index,
    st: &State,
    scope: Option<&BTreeSet<String>>,
    asked: bool,
) -> Option<Vec<String>> {
    let kept = kept_ids(ix, st)?;
    let old = idn_common::epoch::secs().saturating_sub(ix.trash_days() * 86_400);
    let mut synced = BTreeSet::new();
    for top in st.links.keys() {
        synced.extend(link_items(ix, &descendants(ix, top)));
    }
    let mut cands: Vec<(u64, String)> = synced
        .into_iter()
        .filter(|id| scope.is_none_or(|s| s.contains(id)))
        .filter(|id| !asked || !st.links.values().any(|l| l.fetch.contains_key(id)))
        .filter_map(|id| {
            let e = ix.items.get(&id)?;
            let last = e.used.max(e.added);
            let in_place = e
                .sha256
                .as_ref()
                .is_some_and(|sha| st.links.values().any(|l| l.files.contains(sha)));
            (!e.away
                && in_place
                && ix.may_write(&e.path)
                && !kept.contains(&id)
                && ix.holders(&id).is_empty()
                && (asked || last < old))
                .then_some((last, id))
        })
        .collect();
    cands.sort();
    Some(cands.into_iter().map(|(_, id)| id).collect())
}

/// The files of items `ids` let go of in that order until `enough` (each still listed,
/// `away`): how many, and their bytes.
fn let_go_of(ix: &mut Index, ids: Vec<String>, enough: &dyn Fn() -> bool) -> (usize, u64) {
    let (mut n, mut bytes) = (0, 0);
    for id in ids {
        if enough() {
            break;
        }
        let Some((f, size)) = ix
            .items
            .get(&id)
            .and_then(|e| Some((ix.full(&e.path)?, e.size)))
        else {
            continue;
        };
        if std::fs::remove_file(&f).is_err() {
            continue;
        }
        if let Some(e) = ix.items.get_mut(&id) {
            e.away = true;
        }
        ix.note_with("changed", &id, Some(json!({"state": "not_local"})));
        n += 1;
        bytes += size;
    }
    (n, bytes)
}

/// The files to fetch made to fit what is kept: an item here only as an entry is fetched
/// when kept and within the size limit (or pinned or asked for), not otherwise (one whose
/// file is here keeps getting its new bytes). Whether anything changed.
fn settle_fetches(ix: &Index, st: &mut State) -> bool {
    // (Asked for, then deleted or merged away: no longer asked for.)
    let before = st.wanted.len();
    st.wanted
        .retain(|id| ix.items.get(id).is_some_and(|e| e.away));
    let mut changed = st.wanted.len() != before;
    let asked = asked_ids(ix, st);
    let kept = st.on_demand.then_some(&asked);
    let keeps = |id: &str| {
        kept.is_none_or(|k| k.contains(id))
            && (asked.contains(id) || ix.items.get(id).is_none_or(|e| !ix.too_big_to_sync(e.size)))
    };
    for (top, l) in st.links.iter_mut() {
        let before = l.fetch.len();
        l.fetch
            .retain(|id, _| keeps(id) || ix.items.get(id).is_some_and(|e| !e.away));
        changed |= l.fetch.len() != before;
        // (No longer waited for: no longer asked for.)
        let shas: BTreeSet<&String> = l.fetch.values().map(|f| &f.sha256).collect();
        let before = l.missing.len();
        l.missing.retain(|s| shas.contains(s));
        changed |= l.missing.len() != before;
        for id in link_items(ix, &descendants(ix, top)) {
            let Some(e) = ix.items.get(&id) else { continue };
            let Some(sha) = &e.sha256 else { continue };
            if e.away && keeps(&id) && !l.fetch.contains_key(&id) && !l.choices.contains_key(&id) {
                l.fetch.insert(
                    id,
                    Fetch {
                        sha256: sha.clone(),
                        why: String::new(),
                    },
                );
                changed = true;
            }
        }
    }
    changed
}

impl crate::Library {
    /// The sync of chosen sets between campuses ([`crate::kinds::SYNC`]).
    pub fn sync_status(&self) -> io::Result<Value> {
        self.ask_json(crate::kinds::SYNC, b"{}")
    }

    /// Syncs top-level set `set` with the other campuses: `mode` `both`, `publish`, `take`
    /// or `off` (an administrator's token, [`set_admin_token`](Self::set_admin_token)).
    /// The sync as it is now.
    pub fn sync_set(&self, set: &str, mode: &str) -> io::Result<Value> {
        let v = json!({"set": set, "mode": mode});
        self.ask_json(crate::kinds::SYNC, v.to_string().as_bytes())
    }

    /// The sync's options (each `None` left as it is): this campus's name, index changes
    /// only inside the place's hours, a plain folder as the place (`Some("")`: none, the
    /// site's cloud remote then), files held on demand only. An administrator's token. The
    /// sync as it is now.
    pub fn sync_options(
        &self,
        name: Option<&str>,
        index_in_hours: Option<bool>,
        folder: Option<&str>,
        on_demand: Option<bool>,
    ) -> io::Result<Value> {
        let mut v = serde_json::Map::new();
        if let Some(n) = name {
            v.insert("name".into(), json!(n));
        }
        if let Some(h) = index_in_hours {
            v.insert("index_in_hours".into(), json!(h));
        }
        if let Some(f) = folder {
            v.insert("folder".into(), json!(f));
        }
        if let Some(o) = on_demand {
            v.insert("on_demand".into(), json!(o));
        }
        self.ask_json(crate::kinds::SYNC, Value::Object(v).to_string().as_bytes())
    }

    /// The synced sets in the place, to choose one to take ([`crate::kinds::SYNC_PLACE`]).
    pub fn sync_place(&self) -> io::Result<Value> {
        self.ask_json(crate::kinds::SYNC_PLACE, b"{}")
    }

    /// `holder`'s pins on the library's machine when it syncs on-demand: `how` `set`,
    /// `add` or `remove`, items `ids`, sets `sets` and, per set, kinds of entry `kinds`
    /// (the content of those entries only). The holder's count of pins.
    pub fn pins(
        &self,
        holder: &str,
        how: &str,
        ids: &[String],
        sets: &[String],
        kinds: &BTreeMap<String, Vec<String>>,
    ) -> io::Result<usize> {
        let v = json!({"holder": holder, "how": how, "ids": ids, "sets": sets, "kinds": kinds});
        let r = self.ask_json(crate::kinds::PINS, v.to_string().as_bytes())?;
        Ok(r["count"].as_u64().unwrap_or(0) as usize)
    }

    /// `holder`'s pins on the library's machine: `{"count", "ids", "sets", "kinds": {SET:
    /// [kinds]}}`.
    pub fn pinned(&self, holder: &str) -> io::Result<Value> {
        let v = json!({"holder": holder, "how": "list"});
        self.ask_json(crate::kinds::PINS, v.to_string().as_bytes())
    }

    /// One index pass and one files pass of the sync run at once on the library's
    /// machine; the sync's state once they are done ([`crate::kinds::SYNC_NOW`]). An
    /// error when one fails, or when none has finished within `wait` (the pass goes on).
    pub fn sync_now(&self, wait: Duration) -> io::Result<Value> {
        let v = json!({ "wait_s": wait.as_secs().max(1) });
        self.ask_long(crate::kinds::SYNC_NOW, v, wait + Duration::from_secs(10))
    }

    /// Items here only as entries (`not_local`, `too_big` ones too) fetched now: how many
    /// are on their way.
    pub fn fetch_here(&self, ids: &[String]) -> io::Result<usize> {
        let v = json!({ "ids": ids });
        let r = self.ask_json(crate::kinds::FETCH, v.to_string().as_bytes())?;
        Ok(r["fetching"].as_u64().unwrap_or(0) as usize)
    }

    /// Files of synced items let go of on the library's machine when it syncs on demand
    /// ([`crate::kinds::SYNC_LET_GO`]): items `ids` and the items of set `set`; neither,
    /// every synced item. `{"files", "bytes", "kept"}`.
    pub fn sync_let_go(&self, ids: &[String], set: Option<&str>) -> io::Result<Value> {
        let v = json!({"ids": ids, "set": set});
        self.ask_json(crate::kinds::SYNC_LET_GO, v.to_string().as_bytes())
    }

    /// Settles item `id` another campus changed while this one did too: `theirs` takes
    /// the other campus's version. The item as it is now.
    pub fn choose(&self, id: &str, theirs: bool) -> io::Result<Value> {
        let v = json!({"id": id, "take": if theirs { "theirs" } else { "mine" }});
        self.ask_json(crate::kinds::CHOOSE, v.to_string().as_bytes())
    }
}

/// `records` in batches of at most [`BATCH_MAX`] records and [`BATCH_BYTES`] bytes. One
/// record larger than that alone (a set of very many entries) goes as parts
/// ([`parts`]), each a record of its own, put together again where they are read
/// ([`Whole`]).
fn batches(records: &[Value]) -> Vec<Vec<Value>> {
    let mut out: Vec<Vec<Value>> = Vec::new();
    let mut cur: Vec<Value> = Vec::new();
    let mut bytes = 0;
    let split: Vec<Value> = records
        .iter()
        .flat_map(|r| {
            let b = encode(r);
            if b.len() > BATCH_BYTES {
                parts(r["id"].as_str().unwrap_or(""), &b)
            } else {
                vec![r.clone()]
            }
        })
        .collect();
    for r in &split {
        let size = encode(r).len();
        if !cur.is_empty() && (cur.len() >= BATCH_MAX || bytes + size > BATCH_BYTES) {
            out.push(std::mem::take(&mut cur));
            bytes = 0;
        }
        bytes += size;
        cur.push(r.clone());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The bytes of one part of a record sent in parts (as base64 they stay well inside a
/// batch).
const PART_BYTES: usize = 384 << 10;

/// A record too large for one batch (its encoded `bytes`; `id`: what it is about, for a
/// reader's log) as parts in order: `{"t": "part", "id", "key", "i", "n", "b"}`, `key`
/// the same on all of one record, `b` the part's bytes as base64.
fn parts(id: &str, bytes: &[u8]) -> Vec<Value> {
    use sha2::{Digest, Sha256};
    let key = idn_common::hex::hex(&Sha256::digest(bytes)[..8]);
    let n = bytes.len().div_ceil(PART_BYTES);
    bytes
        .chunks(PART_BYTES)
        .enumerate()
        .map(|(i, c)| {
            json!({"t": "part", "id": id, "key": key, "i": i, "n": n,
                   "b": idn_common::text::base64(c)})
        })
        .collect()
}

/// A campus's records as they are read from its batches, those sent in parts
/// ([`parts`]) put together again. Records count as read only up to a batch that ends
/// with no record half here: one whose last parts are not in the place yet is read
/// again, whole, when they are.
#[derive(Default)]
struct Whole {
    /// The records read whole, up to the last batch that ended between records.
    recs: VecDeque<Value>,
    /// Those read since, and the parts of the record being put together (its key).
    since: Vec<Value>,
    open: Option<(String, Vec<u8>, u64)>,
}

impl Whole {
    /// One batch's records read. Whether everything so far is whole (the batch counts
    /// as read).
    fn batch(&mut self, records: Vec<Value>) -> bool {
        for r in records {
            if r["t"] != "part" {
                // (A record between the parts of another: that one was never finished.)
                self.open = None;
                self.since.push(r);
                continue;
            }
            let (key, i) = (
                r["key"].as_str().unwrap_or(""),
                r["i"].as_u64().unwrap_or(0),
            );
            let Some(b) = r["b"].as_str().and_then(idn_common::text::unbase64) else {
                self.open = None;
                continue;
            };
            match &mut self.open {
                Some((k, bytes, next)) if k == key && *next == i => {
                    bytes.extend_from_slice(&b);
                    *next += 1;
                }
                _ if i == 0 => self.open = Some((key.to_owned(), b, 1)),
                // (Not the part that comes next: what was begun is left.)
                _ => self.open = None,
            }
            if let Some((_, bytes, next)) = &self.open
                && Some(*next) == r["n"].as_u64()
            {
                match decode(bytes) {
                    Some(v) => self.since.push(v),
                    None => idn_open_protocol::log::log(&format!(
                        "library: sync: a change sent in parts can't be read: left out: {}",
                        r["id"].as_str().unwrap_or("")
                    )),
                }
                self.open = None;
            }
        }
        if self.open.is_some() {
            return false;
        }
        self.recs.extend(self.since.drain(..));
        true
    }
}

/// A set whose state is larger than this (encoded) has only its last two states kept…
const HIST_LARGE: usize = 256 << 10;
/// …and one larger than this is sent as what changed ([`changes`]) when that is less
/// than half of it.
const WHOLE_UNDER: usize = 16 << 10;

/// A set holding at least this many items and entries is remembered when it is found
/// as agreed ([`Link::same`]).
const SAME_FROM: usize = 2000;

/// The maps of a set's state that hold one thing a key.
const BY_THING: [&str; 5] = ["entries", "folders", "layout", "placed", "ordered"];

/// What changed from set state `a` to `b`: `{"top": {field: value}, "gone": [fields],
/// MAP: {"set": {key: value}, "del": [keys]}}` for each of [`BY_THING`] that both hold
/// as maps. [`changed`] makes `b` of `a` and it.
fn changes(a: &Value, b: &Value) -> Value {
    let (Some(am), Some(bm)) = (a.as_object(), b.as_object()) else {
        return json!({"top": b});
    };
    let mut d = Map::new();
    let (mut top, mut gone) = (Map::new(), Vec::new());
    for (k, v) in bm {
        let was = am.get(k);
        if was == Some(v) {
            continue;
        }
        match (was.and_then(Value::as_object), v.as_object()) {
            (Some(x), Some(y)) if BY_THING.contains(&k.as_str()) => {
                let set: Map<String, Value> = y
                    .iter()
                    .filter(|(i, t)| x.get(*i) != Some(*t))
                    .map(|(i, t)| (i.clone(), t.clone()))
                    .collect();
                let del: Vec<&String> = x.keys().filter(|i| !y.contains_key(*i)).collect();
                d.insert(k.clone(), json!({"set": set, "del": del}));
            }
            _ => {
                top.insert(k.clone(), v.clone());
            }
        }
    }
    gone.extend(am.keys().filter(|k| !bm.contains_key(*k)).cloned());
    d.insert("top".into(), Value::Object(top));
    d.insert("gone".into(), json!(gone));
    Value::Object(d)
}

/// Set state `a` with the changes `d` ([`changes`]) made.
fn changed(a: &Value, d: &Value) -> Value {
    let mut out = a.clone();
    let Some(o) = out.as_object_mut() else {
        return d["top"].clone();
    };
    for k in strs(&d["gone"]) {
        o.remove(&k);
    }
    for (k, v) in d["top"].as_object().into_iter().flatten() {
        o.insert(k.clone(), v.clone());
    }
    for k in BY_THING {
        let Some(c) = d.get(k) else { continue };
        let Some(m) = o.get_mut(k).and_then(Value::as_object_mut) else {
            continue;
        };
        for i in strs(&c["del"]) {
            m.remove(&i);
        }
        for (i, t) in c["set"].as_object().into_iter().flatten() {
            m.insert(i.clone(), t.clone());
        }
    }
    out
}

/// A set's change `r` with the set's whole state in it (`now`): as it came, or, when it
/// came as what changed (`d`, made from the state with hash `was`, giving the state
/// with hash `h`), made from that state as this campus keeps it. `None`: that state
/// isn't kept here, or doesn't give `h`; the set is asked for whole ([`Link::need`]).
fn whole(l: &mut Link, r: &Value) -> Option<Value> {
    if r["k"] != "set" {
        return Some(r.clone());
    }
    let id = r["id"].as_str().unwrap_or("");
    if r["d"].is_null() {
        l.need.remove(id);
        return Some(r.clone());
    }
    let was = r["was"].as_str().unwrap_or("");
    let from = l
        .sets
        .get(id)
        .into_iter()
        .chain(l.hist.get(id).into_iter().flatten())
        .find(|v| hash(v) == was);
    let now = from
        .map(|a| changed(a, &r["d"]))
        .filter(|n| r["h"].as_str() == Some(hash(n).as_str()));
    let Some(now) = now else {
        l.need.insert(id.to_owned(), was.to_owned());
        return None;
    };
    let mut out = r.clone();
    if let Some(m) = out.as_object_mut() {
        m.remove("d");
        m.remove("h");
        m.insert("now".into(), now);
    }
    Some(out)
}

/// A batch's path in the place.
fn batch_path(top: &str, campus: &str, n: u64) -> String {
    format!("{top}/c/{campus}/{n:012}")
}

fn encode(v: &Value) -> Vec<u8> {
    index::cbor::encode(v)
}

fn decode(b: &[u8]) -> Option<Value> {
    index::cbor::decode(b)
}

/// `v` as text with its keys in order, at every depth (the same state, the same text).
fn canonical(v: &Value) -> String {
    fn put(v: &Value, out: &mut String) {
        match v {
            Value::Object(m) => {
                out.push('{');
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String(k.clone()).to_string());
                    out.push(':');
                    put(&m[k], out);
                }
                out.push('}');
            }
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    put(x, out);
                }
                out.push(']');
            }
            _ => out.push_str(&v.to_string()),
        }
    }
    let mut s = String::new();
    put(v, &mut s);
    s
}

/// A short hash of state `v` (16 hex digits).
fn hash(v: &Value) -> String {
    use sha2::{Digest, Sha256};
    idn_common::hex::hex(&Sha256::digest(canonical(v).as_bytes())[..8])
}

/// What sync takes along of an item (not where its file sits, nor its times).
fn item_json(e: &Entry) -> Value {
    let mut v = json!({"size": e.size, "sha256": e.sha256, "title": e.title, "tags": e.tags,
        "kind": e.kind});
    if let Some(a) = &e.attached_to {
        v["attached_to"] = json!(a);
        v["role"] = json!(e.role);
    }
    if !e.data.is_empty() {
        v["data"] = Value::Object(
            e.data
                .keys()
                .filter_map(|h| Some((h.clone(), e.data_of(h)?)))
                .collect(),
        );
    }
    if let Some(f) = &e.font {
        v["font"] = json!({"family": f.family, "style": f.style, "weight": f.weight});
    }
    v
}

/// What sync takes along of a set: with its entries and folders (by id; an entry
/// without its `rev`, which is each campus's own count) and its layout, where it has any.
fn set_json(s: &Set) -> Value {
    let mut v = json!({"name": s.name, "parent": s.parent, "holder": s.holder, "items": s.items,
        "children": s.children, "rights": s.rights.as_ref().map(index::Rights::to_json)});
    if s.entries.is_empty() && s.folders.is_empty() {
        // (Only media items: their order is the layout, as before there were layouts.)
        return v;
    }
    let entries: Map<String, Value> = s
        .entries
        .iter()
        .map(|(id, e)| (id.clone(), entry_json(e)))
        .collect();
    let folders: Map<String, Value> = s
        .folders
        .iter()
        .map(|(id, f)| (id.clone(), f.to_json()))
        .collect();
    v["entries"] = Value::Object(entries);
    v["folders"] = Value::Object(folders);
    v["layout"] = json!(s.layout);
    v["layout_at"] = json!(s.layout_at);
    // (When each thing was put where it is, and each list's order given.)
    v["placed"] = json!(s.placed);
    v["ordered"] = json!(s.ordered);
    v
}

/// What sync takes along of a set's entry: as the API answers it, without what is each
/// campus's own (its `rev`, whether its item is missing here).
fn entry_json(e: &index::SetEntry) -> Value {
    let mut v = e.to_json();
    if let Some(m) = v.as_object_mut() {
        m.remove("rev");
        m.remove("missing");
    }
    v
}

/// Top-level set `top` and every set under it, the top first.
fn descendants(ix: &Index, top: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut todo = VecDeque::from([top.to_owned()]);
    while let Some(s) = todo.pop_front() {
        let Some(set) = ix.sets.get(&s) else { continue };
        if !seen.insert(s.clone()) {
            continue;
        }
        todo.extend(set.children.iter().cloned());
        out.push(s);
    }
    out
}

/// As [`descendants`], without the sets this campus keeps to itself (kept when another
/// campus deleted them, or left out) and the sets under those.
fn synced_sets(ix: &Index, top: &str, l: &Link) -> Vec<String> {
    if l.own.is_empty() && l.out.is_empty() {
        return descendants(ix, top);
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut todo = VecDeque::from([top.to_owned()]);
    while let Some(s) = todo.pop_front() {
        let Some(set) = ix.sets.get(&s) else { continue };
        if l.own.contains_key(&s) || l.out.contains(&s) || !seen.insert(s.clone()) {
            continue;
        }
        todo.extend(set.children.iter().cloned());
        out.push(s);
    }
    out
}

/// Whether set `id` here is one this campus keeps to itself, or under one.
fn kept_apart(ix: &Index, l: &Link, id: &str) -> bool {
    let mut at = id;
    for _ in 0..=index::MAX_SET_DEPTH {
        if l.own.contains_key(at) || l.out.contains(at) {
            return true;
        }
        match ix.sets.get(at).and_then(|s| s.parent.as_deref()) {
            Some(p) => at = p,
            None => return false,
        }
    }
    false
}

/// The strings of a JSON list.
fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(str::to_owned))
        .collect()
}

/// `id` put into `into` where it stands in `src`: after the nearest one before it there
/// that `into` has, else first.
fn put_as_in(src: &[String], id: &str, into: &mut Vec<String>) {
    if into.iter().any(|x| x == id) {
        return;
    }
    let i = src.iter().position(|x| x == id).unwrap_or(src.len());
    let at = src[..i.min(src.len())]
        .iter()
        .rev()
        .find_map(|b| into.iter().position(|x| x == b))
        .map_or(0, |p| p + 1);
    into.insert(at, id.to_owned());
}

/// A set's state `v` given entries, folders and a layout, when it has media items alone.
fn with_layout(v: &mut Value, layout_at: &Value) {
    if v["layout"].is_null() {
        v["layout"] = json!(lists(v));
        v["entries"] = json!({});
        v["folders"] = json!({});
        v["layout_at"] = layout_at.clone();
        v["placed"] = json!({});
        v["ordered"] = json!({});
    }
}

/// Entry `id` of set state `from` put into `v`, in the list it is in there (the top's
/// when `v` has no such folder), where it stands there.
fn put_entry(v: &mut Value, from: &Value, id: &str) {
    let Some(e) = from["entries"].get(id).cloned() else {
        return;
    };
    with_layout(v, &from["layout_at"]);
    v["entries"][id] = e;
    let src = lists(from);
    let f = list_of(&src, id).unwrap_or("").to_owned();
    let to = if f.is_empty() || v["folders"].get(&f).is_some() {
        f.clone()
    } else {
        String::new()
    };
    let mut list = strs(&v["layout"][&to]);
    put_as_in(src.get(&f).map_or(&[][..], Vec::as_slice), id, &mut list);
    v["layout"][&to] = json!(list);
    if let Some(t) = from["placed"].get(id).filter(|_| v["placed"].is_object()) {
        v["placed"][id] = t.clone();
    }
}

/// Entry `id` taken out of set state `v` (its entries and its layout).
fn drop_entry(v: &mut Value, id: &str) {
    if let Some(m) = v["entries"].as_object_mut() {
        m.remove(id);
    }
    if let Some(m) = v["layout"].as_object_mut() {
        for l in m.values_mut().filter_map(Value::as_array_mut) {
            l.retain(|x| x.as_str() != Some(id));
        }
    }
    if let Some(m) = v["placed"].as_object_mut() {
        m.remove(id);
    }
}

/// Media item `id` of set state `from` put into `v` again: among its items, and in the
/// list it is in there (the top's when `v` has no such folder), where it stands there.
fn put_media(v: &mut Value, from: &Value, id: &str) {
    let had = strs(&from["items"]);
    let mut items = strs(&v["items"]);
    if !had.iter().any(|x| x == id) || items.iter().any(|x| x == id) {
        return;
    }
    put_as_in(&had, id, &mut items);
    v["items"] = json!(items);
    if v["layout"].is_null() {
        return;
    }
    let src = lists(from);
    let f = list_of(&src, id).unwrap_or("").to_owned();
    let to = if f.is_empty() || v["folders"].get(&f).is_some() {
        f.clone()
    } else {
        String::new()
    };
    let mut list = strs(&v["layout"][&to]);
    put_as_in(src.get(&f).map_or(&[][..], Vec::as_slice), id, &mut list);
    v["layout"][&to] = json!(list);
    if let Some(t) = from["placed"].get(id).filter(|_| v["placed"].is_object()) {
        v["placed"][id] = t.clone();
    }
}

/// Media item `id` taken out of set state `v` (its items and its layout).
fn drop_media(v: &mut Value, id: &str) {
    let mut items = strs(&v["items"]);
    items.retain(|x| x != id);
    v["items"] = json!(items);
    if let Some(m) = v["layout"].as_object_mut() {
        for l in m.values_mut().filter_map(Value::as_array_mut) {
            l.retain(|x| x.as_str() != Some(id));
        }
    }
    if let Some(m) = v["placed"].as_object_mut() {
        m.remove(id);
    }
}

/// What a media item taken out of a set at this campus only is kept under in
/// [`Link::left`]: the set and the item (an item can be in several sets).
pub(crate) fn out_key(set: &str, item: &str) -> String {
    format!("{set}/{item}")
}

/// Folder `f` taken out of set state `v`, what it holds put into the list it was in:
/// where `order` (a state that holds them so already) has them, else in the folder's
/// place.
fn dissolve(v: &mut Value, f: &str, order: Option<&Value>) {
    if v["folders"].get(f).is_none() {
        return;
    }
    let parent = v["folders"][f]["parent"].as_str().unwrap_or("").to_owned();
    let members = strs(&v["layout"][f]);
    let mut list = strs(&v["layout"][&parent]);
    let at = list.iter().position(|x| x == f).unwrap_or(list.len());
    list.retain(|x| x != f);
    let theirs = order.map(lists).unwrap_or_default();
    let as_there = theirs.get(&parent);
    let mut next = at.min(list.len());
    for m in &members {
        match as_there.filter(|o| o.contains(m)) {
            Some(o) => put_as_in(o, m, &mut list),
            None => {
                list.insert(next.min(list.len()), m.clone());
                next += 1;
            }
        }
        if let Some(t) = order.and_then(|o| o["placed"].get(m)) {
            v["placed"][m.as_str()] = t.clone();
        }
        if v["folders"].get(m).is_some() {
            v["folders"][m.as_str()]["parent"] = if parent.is_empty() {
                Value::Null
            } else {
                json!(parent)
            };
        }
    }
    v["layout"][&parent] = json!(list);
    for k in ["folders", "layout", "placed", "ordered"] {
        if let Some(m) = v[k].as_object_mut() {
            m.remove(f);
        }
    }
}

/// Folder `f` put back into set state `v` as state `src` has it. Of what `src` has in
/// it, the things `v` holds elsewhere for which `pull` says so come into it again, in
/// `src`'s order; the items `back` (taken out of the set with the folder) are in the
/// set and in it again.
fn restore(v: &mut Value, src: &Value, f: &str, pull: &dyn Fn(&str) -> bool, back: &[String]) {
    if src["folders"].get(f).is_none() || v["folders"].get(f).is_some() {
        return;
    }
    with_layout(v, &src["layout_at"]);
    let mut folder = src["folders"][f].clone();
    let mut parent = folder["parent"].as_str().unwrap_or("").to_owned();
    if !parent.is_empty() && v["folders"].get(&parent).is_none() {
        parent.clear();
        folder["parent"] = Value::Null;
    }
    v["folders"][f] = folder;
    let from = lists(src);
    let mut up = strs(&v["layout"][&parent]);
    let src_parent = src["folders"][f]["parent"].as_str().unwrap_or("");
    put_as_in(
        from.get(src_parent).map_or(&[][..], Vec::as_slice),
        f,
        &mut up,
    );
    v["layout"][&parent] = json!(up);
    let mut items = strs(&v["items"]);
    let mut list: Vec<String> = Vec::new();
    for m in from.get(f).into_iter().flatten() {
        if back.contains(m) && !items.contains(m) {
            put_as_in(&strs(&src["items"]), m, &mut items);
            list.push(m.clone());
            continue;
        }
        let now = lists(v);
        let Some(at) = list_of(&now, m).map(str::to_owned) else {
            continue;
        };
        if at == f || !pull(m) {
            continue;
        }
        let mut l = strs(&v["layout"][&at]);
        l.retain(|x| x != m);
        v["layout"][&at] = json!(l);
        list.push(m.clone());
        if let Some(t) = src["placed"].get(m) {
            v["placed"][m.as_str()] = t.clone();
        }
        if v["folders"].get(m).is_some() {
            v["folders"][m.as_str()]["parent"] = json!(f);
        }
    }
    v["items"] = json!(items);
    v["layout"][f] = json!(list);
    for k in ["placed", "ordered"] {
        if let Some(t) = src[k].get(f) {
            v[k][f] = t.clone();
        }
    }
}

/// The folders `ids` of set state `v`, those nearer the top first.
fn top_down(v: &Value, mut ids: Vec<String>) -> Vec<String> {
    let depth = |f: &str| {
        let (mut n, mut at) = (0, f.to_owned());
        while let Some(p) = v["folders"][&at]["parent"].as_str() {
            n += 1;
            at = p.to_owned();
            if n > 64 {
                break;
            }
        }
        n
    };
    ids.sort_by_key(|f| depth(f));
    ids
}

/// What decides, for a folder this campus deleted (deletes staying local) and a thing
/// that was in it, whether the thing is still where the delete put it (so the other
/// campuses keep it in the folder), and which media items left the set with the folder.
struct Folders<'a> {
    still: &'a dyn Fn(&str, &str) -> bool,
    back: &'a dyn Fn(&str) -> Vec<String>,
    /// Whether a media item was taken out of the set at this campus only (the others
    /// keep it in the set, where it was agreed).
    took: &'a dyn Fn(&str) -> bool,
}

/// Set state `v` of this campus ([`set_json`]) as the other campuses are to see it,
/// `agreed` being what was last agreed: with what this campus `left` (deleted, deletes
/// staying local) still in it as agreed, and without what is its `own` (kept when another
/// campus deleted it) or left `out` and never shared.
fn shared(
    mut v: Value,
    agreed: Option<&Value>,
    left: &dyn Fn(&str) -> bool,
    own: &dyn Fn(&str) -> bool,
    out: &dyn Fn(&str) -> bool,
    folders: &Folders<'_>,
) -> Value {
    // Folders first: one this campus deleted is there as agreed, with what the delete
    // moved out of it; one that is this campus's own is not there, what it holds a
    // level up.
    if let Some(a) = agreed {
        let gone: Vec<String> = a["folders"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .filter(|f| left(f) && v["folders"].get(*f).is_none())
            .cloned()
            .collect();
        for f in top_down(a, gone) {
            restore(
                &mut v,
                a,
                &f,
                &|m| (folders.still)(&f, m),
                &(folders.back)(&f),
            );
        }
    }
    let mine: Vec<String> = v["folders"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
        .filter(|f| own(f))
        .cloned()
        .collect();
    for f in mine {
        dissolve(&mut v, &f, agreed);
    }
    let was = agreed.map(|a| strs(&a["children"])).unwrap_or_default();
    let mut ch = strs(&v["children"]);
    ch.retain(|c| !own(c) && (!out(c) || was.contains(c)));
    for c in &was {
        if left(c) {
            put_as_in(&was, c, &mut ch);
        }
    }
    v["children"] = json!(ch);
    let mine: Vec<String> = v["entries"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
        .filter(|id| own(id))
        .cloned()
        .collect();
    for id in mine {
        drop_entry(&mut v, &id);
    }
    let Some(a) = agreed else {
        return v;
    };
    // (In the order they stand in what was agreed: each finds the one before it.)
    let order = lists(a);
    for id in order.values().flatten() {
        if left(id) && a["entries"].get(id).is_some() && v["entries"].get(id).is_none() {
            put_entry(&mut v, a, id);
        }
    }
    // Media items taken out of the set here only: in it as agreed.
    for id in strs(&a["items"]) {
        if (folders.took)(&id) {
            put_media(&mut v, a, &id);
        }
    }
    v
}

/// Set state `v` as the campuses share it, as this campus is to hold it, `local` being
/// what it holds now: without what it left, and with what is its own or left out as it
/// has them.
fn held(mut v: Value, local: Option<&Value>, l: &Link, set: &str) -> Value {
    if l.plain() {
        return v;
    }
    // (Media items taken out of the set here only stay out, unless put in again here.)
    let had = local.map(|s| strs(&s["items"])).unwrap_or_default();
    for i in l.taken_out(set) {
        if !had.contains(&i) {
            drop_media(&mut v, &i);
        }
    }
    let mut ch = strs(&v["children"]);
    ch.retain(|c| !l.left.contains_key(c));
    let here = local.map(|s| strs(&s["children"])).unwrap_or_default();
    for c in &here {
        if l.own.contains_key(c) || l.out.contains(c) {
            put_as_in(&here, c, &mut ch);
        }
    }
    v["children"] = json!(ch);
    // Folders this campus deleted are not here, what they hold a level up (also what
    // the others put into them since); the media items that left the set with one stay
    // out. Folders that are this campus's own are here as it has them.
    loop {
        let f = v["folders"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .find(|f| l.left.contains_key(*f))
            .cloned();
        let Some(f) = f else { break };
        let had = local.map(|s| strs(&s["items"])).unwrap_or_default();
        let out: Vec<String> = strs(&l.left[&f]["out"])
            .into_iter()
            .filter(|i| !had.contains(i))
            .collect();
        dissolve(&mut v, &f, local);
        if !out.is_empty() {
            let mut items = strs(&v["items"]);
            items.retain(|i| !out.contains(i));
            v["items"] = json!(items);
            if let Some(m) = v["layout"].as_object_mut() {
                for list in m.values_mut().filter_map(Value::as_array_mut) {
                    list.retain(|x| x.as_str().is_none_or(|x| !out.iter().any(|o| o == x)));
                }
            }
        }
    }
    if let Some(s) = local {
        let own: Vec<String> = s["folders"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .filter(|f| l.own.contains_key(*f) && v["folders"].get(*f).is_none())
            .cloned()
            .collect();
        for f in top_down(s, own) {
            restore(&mut v, s, &f, &|_| true, &[]);
        }
    }
    let gone: Vec<String> = v["entries"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
        .filter(|id| l.left.contains_key(*id))
        .cloned()
        .collect();
    for id in gone {
        drop_entry(&mut v, &id);
    }
    if let Some(s) = local {
        let order = lists(s);
        for id in order.values().flatten() {
            if l.own.contains_key(id) && s["entries"].get(id).is_some() {
                put_entry(&mut v, s, id);
            }
        }
    }
    v
}

/// This campus's set `s` as the other campuses are to see it ([`shared`]).
fn seen(s: &Set, id: &str, l: &Link) -> Value {
    let v = set_json(s);
    if l.plain() {
        return v;
    }
    let at = where_now(&v);
    shared(
        v,
        l.sets.get(id),
        &|x| l.left.contains_key(x),
        &|x| l.own.contains_key(x),
        &|x| l.out.contains(x),
        &Folders {
            still: &|f, m| still_there(l, &at, l.sets.get(id), f, m),
            back: &|f| l.left.get(f).map(|k| strs(&k["out"])).unwrap_or_default(),
            took: &|x| l.took_out(id, x),
        },
    )
}

/// Where each thing of set state `v` is now: the list it is in and when it was put
/// there.
fn where_now(v: &Value) -> BTreeMap<String, Value> {
    lists(v)
        .into_iter()
        .flat_map(|(list, ids)| {
            ids.into_iter()
                .map(move |id| (id, list.clone()))
                .collect::<Vec<_>>()
        })
        .map(|(id, list)| {
            let t = v["placed"][&id].clone();
            (id, json!([list, t]))
        })
        .collect()
}

/// Whether thing `m`, in folder `f` when this campus deleted the folder, is still where
/// the delete put it (`at`: where each thing is now): not put anywhere by hand since.
/// One the other campuses put into the folder later (`agreed`: the set as last agreed)
/// counts while it is as it came.
fn still_there(
    l: &Link,
    at: &BTreeMap<String, Value>,
    agreed: Option<&Value>,
    f: &str,
    m: &str,
) -> bool {
    let Some(kept) = l.left.get(f) else {
        return false;
    };
    match &kept["members"][m] {
        Value::Null => {
            let came = agreed.map_or(&Value::Null, |a| &a["placed"][m]);
            at.get(m).is_some_and(|w| &w[1] == came)
        }
        w => at.get(m) == Some(w),
    }
}

/// The items in sets `sets` (through their aliases; those in the trash left out), with
/// the items attached to them. Never a recording or an export (nor, through one, what is
/// attached to it): those stay at their campus ([`Entry::local_only`]).
fn link_items(ix: &Index, sets: &[String]) -> BTreeSet<String> {
    let travels = |id: &str| ix.items.get(id).is_some_and(|e| !e.local_only());
    let mut out = BTreeSet::new();
    for s in sets {
        let Some(set) = ix.sets.get(s) else { continue };
        // (Its media items, and the items its entries have as their content.)
        for id in set
            .items
            .iter()
            .chain(set.entries.values().filter_map(|e| e.item.as_ref()))
        {
            let id = ix.resolve(id);
            if travels(id) {
                out.insert(id.to_owned());
                for (a, _) in ix.attachments_of(id) {
                    if travels(&a) {
                        out.insert(a);
                    }
                }
            }
        }
    }
    out
}

/// What this campus sends of one synced set.
#[derive(Default)]
struct Out {
    records: Vec<Value>,
    /// The items' and sets' states agreed once sent (`None`: no longer synced).
    base: Vec<(String, Option<String>)>,
    sets: Vec<(String, Option<Value>)>,
    /// What this campus says of itself, when it changed (with its hash).
    about: Option<(String, Value)>,
    /// What this campus deleted, deletes staying local: each with what is kept of it
    /// ([`Link::left`]) and, for an item or a set, as it was (to take it again from).
    left: Vec<(String, Value, Option<Value>)>,
    /// How many of the link's notes went along.
    notes: usize,
    /// The asks for a whole set answered ([`Link::answered`]).
    answered: Vec<String>,
    /// The deletes this pass saw marked for every campus or with who made them
    /// ([`Link::ev`], [`Link::del`]): forgotten once it is sent.
    said: Vec<String>,
}

/// What changed in synced set `top` since it was last agreed.
fn outgoing(ix: &Index, top: &str, l: &Link, st: &State) -> Out {
    let mut out = Out::default();
    let Some(top_set) = ix.sets.get(top) else {
        return out;
    };
    let folder = top_set.name.clone();
    let at = now_ms();
    out.records.extend(l.notes.iter().cloned());
    out.notes = l.notes.len();
    out.said = l.ev.iter().chain(l.del.keys()).cloned().collect();
    let sets = synced_sets(ix, top, l);
    // (Sets under the top deleted here, deletes staying local: left, as said below.)
    let sets_gone: Vec<&String> = l
        .sets
        .keys()
        .filter(|s| l.local && !ix.sets.contains_key(*s) && !l.ev.contains(*s))
        .collect();
    for s in &sets {
        let set = &ix.sets[s];
        let agreed = l.sets.get(s);
        // (A large set found as agreed before, nothing of it or of the link changed
        // since: nothing to send.)
        let large = set.items.len() + set.entries.len() >= SAME_FROM;
        if large
            && sets_gone.is_empty()
            && l.ev.is_empty()
            && l.same
                .borrow()
                .get(s)
                .is_some_and(|(t, was)| *t == l.turn && was == set)
        {
            continue;
        }
        // Entries deleted here since, deletes staying local: left, the others keep
        // theirs. (The second of an entry kept twice goes everywhere: a choice made.)
        let mut gone: Vec<&String> = Vec::new();
        if l.local {
            let was = agreed.and_then(|a| a["entries"].as_object());
            for (id, e) in was.into_iter().flatten() {
                if !set.entries.contains_key(id)
                    && e["conflict_of"].is_null()
                    && !l.left.contains_key(id)
                    && !l.own.contains_key(id)
                    && !l.ev.contains(id)
                {
                    gone.push(id);
                    let (by, at) = l.who_deleted(ix, id, at);
                    out.records.push(
                        json!({"k": "let_go", "id": id, "what": "entry", "at": at, "by": by}),
                    );
                    out.left.push((
                        id.clone(),
                        json!({"what": "entry", "name": e["name"], "at": at, "by": by, "set": s}),
                        None,
                    ));
                }
            }
        }
        // Folders deleted here since, deletes staying local: left too, the others keep
        // each with what it holds. Kept with it: where the delete put what it held
        // (a thing put elsewhere by hand later travels), and the media items that left
        // the set with it.
        let mine = set_json(set);
        let at_now = where_now(&mine);
        let mut fresh: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if l.local {
            let was = agreed.and_then(|a| a["folders"].as_object());
            for (f, fv) in was.into_iter().flatten() {
                if set.folders.contains_key(f)
                    || l.left.contains_key(f)
                    || l.own.contains_key(f)
                    || l.ev.contains(f)
                {
                    continue;
                }
                let a = agreed.expect("has folders");
                let held = strs(&a["layout"][f]);
                let members: Map<String, Value> = held
                    .iter()
                    .filter_map(|m| Some((m.clone(), at_now.get(m)?.clone())))
                    .collect();
                let had = strs(&a["items"]);
                let back: Vec<String> = held
                    .iter()
                    .filter(|m| had.contains(m) && !set.items.contains(m))
                    .cloned()
                    .collect();
                gone.push(f);
                let (by, at) = l.who_deleted(ix, f, at);
                out.records
                    .push(json!({"k": "let_go", "id": f, "what": "folder", "at": at, "by": by}));
                out.left.push((
                    f.clone(),
                    json!({"what": "folder", "name": fv["name"], "at": at, "by": by, "set": s,
                        "members": members, "out": back}),
                    None,
                ));
                fresh.insert(f.clone(), back);
            }
        }
        // Media items taken out of the set here since, deletes staying local: out here
        // only, the others keep them in theirs. (Not one that left with a folder, one
        // merged into another, or one taken out for every campus.)
        let mut took: Vec<String> = Vec::new();
        if l.local
            && let Some(a) = agreed
        {
            let with_folder: Vec<String> = fresh
                .values()
                .flatten()
                .cloned()
                .chain(
                    l.left
                        .values()
                        .filter(|k| k["what"] == "folder" && k["set"] == s.as_str())
                        .flat_map(|k| strs(&k["out"])),
                )
                .collect();
            for id in strs(&a["items"]) {
                let key = out_key(s, &id);
                let e = ix
                    .items
                    .get(&id)
                    .or_else(|| ix.trash.get(&id).map(|t| &t.entry));
                let Some(e) = e else { continue };
                if set.items.iter().any(|x| ix.resolve(x) == id)
                    || ix.aliases.contains_key(&id)
                    || l.left.contains_key(&key)
                    || l.ev.contains(&key)
                    || with_folder.contains(&id)
                {
                    continue;
                }
                let name = e.path.rsplit('/').next().unwrap_or(&e.path);
                // (Who took it out and when, as said with the call.)
                let (by, at) = l.who_deleted(ix, &key, at);
                out.left.push((
                    key,
                    json!({"what": "set_item", "name": name, "at": at, "by": by, "set": s,
                        "item": id}),
                    None,
                ));
                took.push(id);
            }
        }
        let j = if gone.is_empty() && sets_gone.is_empty() && took.is_empty() {
            seen(set, s, l)
        } else {
            shared(
                mine,
                agreed,
                &|x| {
                    l.left.contains_key(x)
                        || gone.iter().any(|g| *g == x)
                        || sets_gone.iter().any(|g| *g == x)
                },
                &|x| l.own.contains_key(x),
                &|x| l.out.contains(x),
                &Folders {
                    still: &|f, m| fresh.contains_key(f) || still_there(l, &at_now, agreed, f, m),
                    back: &|f| match fresh.get(f) {
                        Some(b) => b.clone(),
                        None => l.left.get(f).map(|k| strs(&k["out"])).unwrap_or_default(),
                    },
                    took: &|x| l.took_out(s, x) || took.iter().any(|t| t == x),
                },
            )
        };
        if agreed != Some(&j) {
            let mut r = json!({"k": "set", "id": s, "was": agreed.map(hash)});
            // A large set goes as what changed, when that is much less than all of it
            // (a campus that can't make the set of that asks for it whole).
            let size = encode(&j).len();
            let d = agreed
                .filter(|_| size > WHOLE_UNDER)
                .map(|a| changes(a, &j))
                .filter(|d| encode(d).len() < size / 2);
            match d {
                Some(d) => {
                    r["d"] = d;
                    r["h"] = json!(hash(&j));
                }
                None => r["now"] = j.clone(),
            }
            // What was deleted here for every campus, of what the set held.
            let ev: Vec<&String> =
                l.ev.iter()
                    .filter(|x| {
                        agreed.is_some_and(|a| {
                            a["entries"].get(*x).is_some() || a["folders"].get(*x).is_some()
                        })
                    })
                    .collect();
            if !ev.is_empty() {
                r["ev"] = json!(ev);
            }
            // Who deleted each entry and folder of it that went (not one let go of), and
            // when: `{id: {"by", "at"}}`.
            let del: Map<String, Value> = l
                .del
                .iter()
                .filter(|(x, _)| {
                    agreed.is_some_and(|a| {
                        a["entries"].get(*x).is_some() || a["folders"].get(*x).is_some()
                    }) && !set.entries.contains_key(*x)
                        && !set.folders.contains_key(*x)
                        && !gone.iter().any(|g| g == x)
                })
                .map(|(x, d)| (x.clone(), d.clone()))
                .collect();
            if !del.is_empty() {
                r["del"] = Value::Object(del);
            }
            out.records.push(r);
            out.sets.push((s.clone(), Some(j)));
        } else if large && sets_gone.is_empty() && gone.is_empty() {
            l.same.borrow_mut().insert(s.clone(), (l.turn, set.clone()));
        }
    }
    for (s, was) in &l.sets {
        if sets.contains(s) {
            continue;
        }
        // (One kept apart here stays as it was agreed: nothing said of it.)
        if ix.sets.contains_key(s) && kept_apart(ix, l, s) {
            continue;
        }
        if l.local && !ix.sets.contains_key(s) && !l.ev.contains(s) {
            // Deleted here, deletes staying local: the others keep theirs.
            let (by, at) = l.who_deleted(ix, s, at);
            out.records
                .push(json!({"k": "let_go", "id": s, "what": "set", "at": at, "by": by}));
            out.left.push((
                s.clone(),
                json!({"what": "set", "name": was["name"], "at": at, "by": by}),
                Some(json!({"k": "set", "id": s, "now": was})),
            ));
        } else {
            let (by, at) = l.who_deleted(ix, s, at);
            let mut r = json!({"k": "set_gone", "id": s, "was": hash(was), "at": at, "by": by});
            if l.ev.contains(s) {
                r["ev"] = json!(true);
            }
            out.records.push(r);
        }
        out.sets.push((s.clone(), None));
    }
    // A campus that couldn't make a set of what changed is sent it whole, as agreed
    // here, once.
    for (c, a) in &l.far {
        for (s, h) in a["need"].as_object().into_iter().flatten() {
            let key = format!("{c}/{s}/{}", h.as_str().unwrap_or(""));
            if l.answered.contains(&key) || out.sets.iter().any(|(x, _)| x == s) {
                continue;
            }
            if let Some(now) = l.sets.get(s) {
                out.records
                    .push(json!({"k": "set", "id": s, "now": now, "again": true}));
                out.answered.push(key);
            }
        }
    }
    let mut items = link_items(ix, &sets);
    // (A media item taken out of a set here only is still shared: its changes go and
    // come as before.)
    let out_here = l
        .left
        .values()
        .chain(out.left.iter().map(|(_, k, _)| k))
        .filter(|k| k["what"] == "set_item" && sets.iter().any(|s| k["set"] == s.as_str()))
        .filter_map(|k| k["item"].as_str())
        .filter(|i| ix.items.get(*i).is_some_and(|e| !e.local_only()));
    items.extend(out_here.map(str::to_owned));
    // (The items of sets left out here: not said to have left.)
    let apart: BTreeSet<String> = if l.out.is_empty() {
        BTreeSet::new()
    } else {
        let all = descendants(ix, top);
        let out_sets: Vec<String> = all
            .into_iter()
            .filter(|s| !sets.contains(s) && !l.own.contains_key(s))
            .collect();
        link_items(ix, &out_sets)
    };
    for id in &items {
        let e = &ix.items[id];
        // (Not yet hashed, its bytes on their way in, or waiting for a choice: later.
        // One kept when another campus deleted it is this campus's own; one put back
        // from the trash is taken again first.)
        if e.sha256.is_none()
            || l.fetch.contains_key(id)
            || l.choices.contains_key(id)
            || l.own.contains_key(id)
            || l.left.contains_key(id)
        {
            continue;
        }
        let j = item_json(e);
        let h = hash(&j);
        if l.base.get(id) != Some(&h) {
            let name = e.path.rsplit('/').next().unwrap_or(&e.path);
            let mut r = json!({"k": "item", "id": id, "was": l.base.get(id), "now": j,
                "name": name, "folder": folder});
            // (A choice made here: said, so a campus that chose otherwise at once sees it.)
            if l.chose.get(id).is_some_and(|c| c["kept"] == h.as_str()) {
                r["chose"] = json!(true);
            }
            out.records.push(r);
            out.base.push((id.clone(), Some(h)));
        }
    }
    for (id, was) in &l.base {
        if items.contains(id) || apart.contains(id) {
            continue;
        }
        if let Some(to) = ix.aliases.get(id) {
            out.records
                .push(json!({"k": "alias", "id": id, "from": id, "to": to}));
        } else if ix.trash.contains_key(id) || !ix.items.contains_key(id) {
            if l.local && !l.ev.contains(id) {
                // Deleted here, deletes staying local: the others keep theirs.
                let t = ix.trash.get(id).map(|t| &t.entry);
                let name = t.map(|e| e.path.rsplit('/').next().unwrap_or(&e.path).to_owned());
                let (by, at) = l.who_deleted(ix, id, at);
                out.records
                    .push(json!({"k": "let_go", "id": id, "what": "item", "at": at, "by": by}));
                out.left.push((
                    id.clone(),
                    json!({"what": "item", "name": name, "at": at, "by": by}),
                    t.map(|e| {
                        json!({"k": "item", "id": id, "now": item_json(e), "name": name,
                            "folder": folder})
                    }),
                ));
            } else {
                let (by, at) = l.who_deleted(ix, id, at);
                let mut r = json!({"k": "item_gone", "id": id, "was": was, "at": at, "by": by});
                if l.ev.contains(id) {
                    r["ev"] = json!(true);
                }
                out.records.push(r);
            }
        } else {
            out.records.push(json!({"k": "item_left", "id": id}));
        }
        out.base.push((id.clone(), None));
    }
    let marks: Map<String, Value> = ix
        .marks
        .iter()
        .filter_map(|(h, ids)| {
            let ids: Vec<&String> = ids.iter().filter(|i| items.contains(*i)).collect();
            (!ids.is_empty()).then(|| (h.clone(), json!(ids)))
        })
        .collect();
    let mut about = json!({"name": st.name, "set": folder, "marks": marks});
    // Files this campus waits for that the place hasn't got: the campus that has one
    // sends it.
    let wants: Vec<&String> = l.missing.iter().take(MAX_WANTS).collect();
    if !wants.is_empty() {
        about["wants"] = json!(wants);
    }
    // Sets this campus must be sent whole (it couldn't make them of what changed).
    if !l.need.is_empty() {
        about["need"] = json!(l.need);
    }
    let h = hash(&about);
    if h != l.told {
        out.about = Some((h, about));
    }
    out
}

/// One campus's part of [`Incoming`]: its id, its changes in order, its last batch read,
/// and what it says of itself.
type FromCampus = (String, VecDeque<Value>, Option<u64>, Option<Value>);

/// What the other campuses sent for one synced set.
#[derive(Default)]
struct Incoming {
    campuses: Vec<FromCampus>,
    /// Their `seen` read this pass (Unix ms, each campus's clock; `None`: no file).
    seen: Vec<(String, Option<u64>)>,
    /// This campus's own `seen` written this pass.
    seen_put: bool,
}

/// Takes in what came for synced set `top`. A change made against a state this campus
/// hasn't seen yet waits while another campus's changes that may bring it are taken in;
/// what is left then is a choice to make. Whether the index changed.
fn take_in(ix: &mut Index, top: &str, me: &str, l: &mut Link, inc: Incoming) -> bool {
    let mut changed = false;
    let mut queues: Vec<(String, VecDeque<Value>)> = Vec::new();
    if inc.campuses.iter().any(|(_, recs, ..)| !recs.is_empty()) {
        l.turn += 1;
    }
    for (c, recs, last, about) in inc.campuses {
        if let Some(n) = last {
            l.read.insert(c.clone(), n);
        }
        if let Some(a) = about {
            l.far.insert(c.clone(), a);
        }
        queues.push((c, recs));
    }
    loop {
        let mut moved = false;
        for (c, q) in &mut queues {
            while let Some(r) = q.front() {
                // (A set's change with the whole set in it; one that can't be made
                // here is passed over, the set asked for whole.)
                let Some(r) = whole(l, r) else {
                    q.pop_front();
                    moved = true;
                    continue;
                };
                match take_one(ix, top, me, l, c, &r, false) {
                    Some(ch) => {
                        changed |= ch;
                        q.pop_front();
                        moved = true;
                    }
                    None => break,
                }
            }
        }
        if moved {
            continue;
        }
        // Each queue stuck on a change no other brings: a choice.
        let Some((c, q)) = queues.iter_mut().find(|(_, q)| !q.is_empty()) else {
            break;
        };
        let r = q.pop_front().expect("not empty");
        if let Some(r) = whole(l, &r) {
            changed |= take_one(ix, top, me, l, c, &r, true).unwrap_or(false);
        }
    }
    changed
}

/// Takes in one change from campus `from`; `None`: it waits (made against a state not
/// seen here, and not `force`d). Whether the index changed.
fn take_one(
    ix: &mut Index,
    top: &str,
    me: &str,
    l: &mut Link,
    from: &str,
    r: &Value,
    force: bool,
) -> Option<bool> {
    let id = r["id"].as_str().unwrap_or("").to_owned();
    // (Ids and SHA-256s name files here: one that isn't one, from whoever can write to the
    // place, is passed over.)
    if !index::is_id(&id) {
        return Some(false);
    }
    let park = |l: &mut Link| {
        l.parked.insert(id.clone(), json!({"from": from, "r": r}));
        Some(false)
    };
    // A delete made for every campus, and taken as one here.
    let everywhere = r["ev"] == true && !l.refuse;
    let by = |l: &Link| {
        let name = l.far.get(from).map_or(Value::Null, |a| a["name"].clone());
        json!({"campus": from, "name": name})
    };
    match r["k"].as_str().unwrap_or("") {
        // Another campus no longer has it (deletes staying local there): said, kept here.
        "let_go" => {
            l.mark_gone(&id, from, Gone::of(r, kept::LET_GO));
            said_gone(ix, l, &id);
            Some(true)
        }
        // …and has it again.
        "back" => {
            let had = l
                .gone
                .get_mut(&id)
                .is_some_and(|g| g.remove(from).is_some());
            if l.gone.get(&id).is_some_and(BTreeMap::is_empty) {
                l.gone.remove(&id);
            }
            if had {
                said_gone(ix, l, &id);
            }
            Some(had)
        }
        "item" if l.own.contains_key(&id) => Some(false),
        // (Left here: the others' changes wait until it is taken again. So does a change
        // to an item only in sets not taken here now.)
        "item" if l.left.contains_key(&id) => park(l),
        "item" if !l.plain() && !taken_here(ix, top, l, &id, &r["now"]) => park(l),
        "set" if l.own.contains_key(&id) => Some(false),
        "set" if l.left.contains_key(&id) => park(l),
        "set" if !l.plain() && set_apart(ix, l, &id, &r["now"]) => park(l),
        "item" => {
            let now = &r["now"];
            let sha_ok =
                now["sha256"].is_null() || now["sha256"].as_str().is_some_and(index::is_sha);
            let att_ok = now["attached_to"].is_null()
                || now["attached_to"].as_str().is_some_and(index::is_id);
            // (A recording or an export never travels: one said to be a recording, or one
            // here that stays here, passed over.)
            let stays =
                now["kind"] == crate::recording::KIND || ix.get(&id).is_some_and(Entry::local_only);
            if !sha_ok || !att_ok || stays {
                return Some(false);
            }
            let id = ix.resolve(&id).to_owned();
            let n = hash(now);
            let mine = ix.items.get(&id).map(|e| hash(&item_json(e)));
            let base = l.base.get(&id).cloned();
            let was = r["was"].as_str().map(str::to_owned);
            // (A choice made here is answered by this, whatever it says.)
            let chose = l.chose.remove(&id);
            if mine.as_deref() == Some(n.as_str()) {
                l.base.insert(id.clone(), n);
                l.choices.remove(&id);
                return Some(false);
            }
            // Two campuses chose at once, each otherwise (each kept its own, or each took
            // the other's): the choice of the campus with the lower id holds at both.
            if r["chose"] == true
                && let Some(c) = &chose
                && c["other"] == n.as_str()
                && was.as_deref().is_some_and(|w| c["kept"] == w)
            {
                if from < me {
                    put_item(ix, l, &id, r);
                    l.base.insert(id.clone(), n);
                    ix.tell("chosen", &id, Some(json!({"theirs": true, "by": by(l)})));
                    return Some(true);
                }
                return Some(false);
            }
            let clean = mine == base;
            if clean && (was == base || (mine.is_none() && !ix.trash.contains_key(&id))) {
                put_item(ix, l, &id, r);
                // (Made against this campus's version there: a choice waiting here is
                // settled by it.)
                if l.choices.remove(&id).is_some() {
                    ix.tell("chosen", &id, Some(json!({"theirs": true, "by": by(l)})));
                }
                l.base.insert(id, n);
                return Some(true);
            }
            if !force && clean {
                return None;
            }
            // Changed here too (or deleted here): both kept, a choice to make.
            if mine.is_none() {
                // (Deleted here: this campus's delete is sent on; theirs is a choice
                // only where the item still is.)
                return Some(false);
            }
            let mut c = r.clone();
            c["from"] = json!(from);
            l.choices.insert(id.clone(), c);
            ix.tell("needs_choice", &id, Some(json!({"from": from})));
            Some(true)
        }
        "item_gone" => {
            let id = ix.resolve(&id).to_owned();
            let mine = ix.items.get(&id).map(|e| hash(&item_json(e)));
            let base = l.base.remove(&id);
            l.choices.remove(&id);
            l.fetch.remove(&id);
            let Some(mine) = mine else {
                return Some(false);
            };
            let changed = Some(&mine) != base.as_ref();
            let used = !changed && used_here(ix, top, l, &id);
            let kept = changed || used;
            if l.local && (!everywhere || kept) {
                // Deletes stay local here (or it is used here): kept, this campus's own
                // from now on.
                let why = if changed {
                    kept::CHANGED_HERE
                } else if used {
                    kept::USED_HERE
                } else if r["ev"] == true {
                    kept::REFUSED
                } else {
                    kept::LOCAL
                };
                l.mark_gone(&id, from, Gone::of(r, why));
                l.own.insert(id.clone(), json!({"what": "item"}));
                said_gone(ix, l, &id);
                return Some(true);
            }
            // (Changed here meanwhile, or used here: kept, and sent again as new.)
            if kept {
                return Some(false);
            }
            let name = ix
                .items
                .get(&id)
                .map(|e| e.path.rsplit('/').next().unwrap_or(&e.path).to_owned());
            if trash(ix, &id, None).is_err() {
                return Some(false);
            }
            l.note_deleted(deleted_record(&id, "item", json!(name), r, from));
            if l.local {
                // (Put back from the trash here, it is back here only: this campus's
                // own, the others still without it.)
                l.mark_gone(&id, from, Gone::of(r, kept::PUT_BACK));
                l.own.insert(id.clone(), json!({"what": "item"}));
            }
            ix.tell("deleted_elsewhere", &id, Some(json!({"by": by(l)})));
            Some(true)
        }
        "item_left" => {
            l.base.remove(&id);
            Some(false)
        }
        "alias" => {
            let (Some(from_id), Some(to)) = (r["from"].as_str(), r["to"].as_str()) else {
                return Some(false);
            };
            if !index::is_id(from_id) || !index::is_id(to) {
                return Some(false);
            }
            // (Only an item this set's sync agreed is merged away: not any item of that id.)
            if ix.items.contains_key(from_id) && !l.base.contains_key(from_id) {
                return Some(false);
            }
            l.base.remove(from_id);
            l.choices.remove(from_id);
            l.fetch.remove(from_id);
            if ix.aliases.get(from_id).map(String::as_str) == Some(to) {
                return Some(false);
            }
            if ix.items.contains_key(from_id) {
                let _ = trash(ix, from_id, Some(to));
            } else {
                ix.put_alias(from_id, to);
                ix.tell("merged", from_id, Some(json!({"into": to})));
            }
            Some(true)
        }
        "set" => {
            let now = &r["now"];
            let here = ix.sets.get(&id).map(set_json);
            let mine = ix.sets.get(&id).map(|s| seen(s, &id, l));
            let base = l.sets.get(&id).cloned();
            // (A set here this sync never agreed nor holds under its top is left alone.)
            if mine.is_some() && base.is_none() && !under_top(ix, top, &id) {
                return Some(false);
            }
            remember(l, &id, now);
            if mine.as_ref() == Some(now) {
                l.sets.insert(id, now.clone());
                return Some(false);
            }
            let was = r["was"].as_str();
            // (Where both started from, when this campus changed the set since.)
            let mut started: Option<Value> = None;
            let taken = match &mine {
                // Changed here since (sent or not): merged from where both started, what
                // each side added and removed kept. The same at both campuses: the one
                // with the lower id's version first.
                // (One sent whole because this campus asked, nothing changed here since:
                // as it is there.)
                Some(m)
                    if (base.as_ref() != Some(m) || was != base.as_ref().map(hash).as_deref())
                        && !(r["again"] == true && base.as_ref() == Some(m)) =>
                {
                    let anc = was
                        .and_then(|w| l.hist.get(&id)?.iter().find(|h| hash(h) == w).cloned())
                        .unwrap_or_else(|| common(m, now));
                    let mut taken = if me < from {
                        merge_sets(&anc, now, m)
                    } else {
                        merge_sets(&anc, m, now)
                    };
                    // (The seconds this merge made hold the change of the campus with the
                    // higher id: said with each, the same at every campus.)
                    let made_by = if me < from { from } else { me };
                    if let Some(es) = taken["entries"].as_object_mut() {
                        for (e, v) in es.iter_mut() {
                            if v["conflict_of"].is_string()
                                && m["entries"].get(e).is_none()
                                && now["entries"].get(e).is_none()
                            {
                                v["conflict_by"] = json!(made_by);
                            }
                        }
                    }
                    started = Some(anc);
                    taken
                }
                _ => now.clone(),
            };
            // Entries another campus deleted, deletes staying local here: kept, this
            // campus's own from now on. (Not the second of an entry kept twice.)
            // (Not one deleted there for every campus, unless that is refused here.) The
            // same for folders: one deleted there stays here, with what it holds.
            let ev = if l.refuse { Vec::new() } else { strs(&r["ev"]) };
            // (What the other campus said of entry or folder `e`'s delete: when, by whom,
            // for every campus or not.)
            let sent_ev = strs(&r["ev"]);
            let one = |e: &str| {
                let mut x = r["del"]
                    .get(e)
                    .filter(|d| d.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                x["ev"] = json!(sent_ev.iter().any(|s| s == e));
                x
            };
            let mut dels: Vec<Value> = Vec::new();
            let mut went: Vec<String> = Vec::new();
            if let Some(m) = &mine {
                // (Of those: an entry whose item is held in use here stays, with the
                // folders it is in.)
                let marked = |x: &str| ix.holders(x).iter().any(|h| !h.contains('@'));
                let at = where_now(m);
                let mut stays: BTreeSet<String> = BTreeSet::new();
                for (e, v) in m["entries"].as_object().into_iter().flatten() {
                    if ev.contains(e)
                        && taken["entries"].get(e).is_none()
                        && v["item"].as_str().is_some_and(marked)
                    {
                        let mut up = e.clone();
                        for _ in 0..=index::MAX_SET_DEPTH + 1 {
                            if !stays.insert(up.clone()) {
                                break;
                            }
                            match at.get(&up).and_then(|w| w[0].as_str()) {
                                Some(f) if !f.is_empty() => up = f.to_owned(),
                                _ => break,
                            }
                        }
                    }
                }
                for (k, what) in [("entries", "entry"), ("folders", "folder")] {
                    for (e, v) in m[k].as_object().into_iter().flatten() {
                        if taken[k].get(e).is_some() {
                            continue;
                        }
                        if ev.contains(e) && !stays.contains(e) {
                            went.push(e.clone());
                            dels.push(deleted_record(e, what, v["name"].clone(), &one(e), from));
                        } else if (l.local || stays.contains(e)) && v["conflict_of"].is_null() {
                            let why = if stays.contains(e) {
                                kept::USED_HERE
                            } else if sent_ev.contains(e) {
                                kept::REFUSED
                            } else {
                                kept::LOCAL
                            };
                            l.mark_gone(e, from, Gone::of(&one(e), why));
                            l.own.insert(e.clone(), json!({"what": what, "set": id}));
                        } else if v["conflict_of"].is_null() {
                            // (Deletes travel here: gone here too.)
                            dels.push(deleted_record(e, what, v["name"].clone(), &one(e), from));
                        }
                    }
                }
            }
            // (Not taken in, the library full of sets: not agreed either, so this campus
            // never sends it on as deleted.)
            if mine.as_ref() != Some(&taken) {
                let put = held(taken.clone(), here.as_ref(), l, &id);
                if here.as_ref() != Some(&put) && !put_set(ix, &id, &put, top) {
                    return Some(false);
                }
            }
            for d in dels {
                l.note_deleted(d);
            }
            // A list's order given here since both agreed, and the other campus's newer
            // one held: said, so whoever gave the one here can be told.
            if let (Some(m), Some(anc)) = (&mine, &started)
                && !m["layout"].is_null()
            {
                let (was, own, got) = (lists(anc), lists(m), lists(&taken));
                let at = |v: &Value, l: &str| {
                    v["ordered"][l]
                        .as_u64()
                        .unwrap_or_else(|| v["layout_at"].as_u64().unwrap_or(0))
                };
                let campus = by(l);
                let rev = ix.sets.get(&id).map_or(0, |s| s.rev);
                for (list, order) in &own {
                    // (As far as both still hold the same things in it.)
                    let Some(now) = got.get(list) else { continue };
                    let both = |a: &Vec<String>, b: &Vec<String>| -> Vec<String> {
                        a.iter().filter(|x| b.contains(x)).cloned().collect()
                    };
                    if was.get(list) != Some(order)
                        && at(m, list) > at(anc, list)
                        && at(&taken, list) != at(m, list)
                        && both(order, now) != both(now, order)
                    {
                        ix.note_with(
                            "set_changed",
                            &id,
                            Some(json!({"what": "layout", "rev": rev,
                                "replaced": {"at": at(m, list), "by": campus,
                                    "folder": list}})),
                        );
                    }
                }
            }
            if !went.is_empty() {
                ix.tell(
                    "deleted_elsewhere",
                    &id,
                    Some(json!({"ids": went, "by": by(l)})),
                );
            }
            // (Agreed as theirs: what the merge added is sent on against it.)
            l.sets.insert(id, now.clone());
            Some(true)
        }
        "set_gone" => {
            // (Only a set this sync agreed: not any set of that id.)
            if l.sets.remove(&id).is_none() {
                return Some(false);
            }
            if l.local && ix.sets.contains_key(&id) && !everywhere {
                // Deletes stay local here: kept, this campus's own from now on.
                let why = if r["ev"] == true {
                    kept::REFUSED
                } else {
                    kept::LOCAL
                };
                l.mark_gone(&id, from, Gone::of(r, why));
                l.own.insert(id.clone(), json!({"what": "set"}));
                return Some(true);
            }
            let name = ix.sets.get(&id).map(|s| s.name.clone());
            let dropped = drop_set(ix, &id);
            if dropped {
                l.note_deleted(deleted_record(&id, "set", json!(name), r, from));
                ix.tell("deleted_elsewhere", &id, Some(json!({"by": by(l)})));
            }
            Some(dropped)
        }
        _ => Some(false),
    }
}

/// What sync deleted here ([`Link::deleted`]): `id` (a `what`, named `name`) by the delete
/// campus `from` sent in record `r` (its `at` and `by`, else now and not known).
fn deleted_record(id: &str, what: &str, name: Value, r: &Value, from: &str) -> Value {
    let g = Gone::of(r, "");
    json!({"id": id, "what": what, "name": name, "at": g.at, "by": g.by, "campus": from,
        "everywhere": g.everywhere})
}

/// Says on the feed which campuses no longer have item `id` (none: all have it again).
fn said_gone(ix: &mut Index, l: &Link, id: &str) {
    if ix.items.contains_key(id) {
        let g = l.gone_at(id).unwrap_or_else(|| json!([]));
        ix.note_with("changed", id, Some(json!({"gone_at": g})));
    }
}

/// Whether item `id` (as another campus says it, `now`) is in a set this campus takes
/// of synced set `top`, or attached to one that is.
fn taken_here(ix: &Index, top: &str, l: &Link, id: &str, now: &Value) -> bool {
    // (No set kept from here: every item of the synced set is.)
    let sets = |m: &BTreeMap<String, Value>| m.values().any(|k| k["what"] == "set");
    if l.out.is_empty() && !sets(&l.left) && !sets(&l.own) {
        return true;
    }
    let of = |id: &str| {
        synced_sets(ix, top, l).iter().any(|s| {
            let s = &ix.sets[s];
            s.items.iter().any(|i| ix.resolve(i) == id)
                || s.entries
                    .values()
                    .any(|e| e.item.as_deref().is_some_and(|i| ix.resolve(i) == id))
        })
    };
    let id = ix.resolve(id);
    of(id)
        || now["attached_to"]
            .as_str()
            .is_some_and(|a| of(ix.resolve(a)))
}

/// Whether set `id` (as another campus says it, `now`) is one not taken here now: kept
/// apart here, or under a set this campus left, keeps apart or waits for.
fn set_apart(ix: &Index, l: &Link, id: &str, now: &Value) -> bool {
    if ix.sets.contains_key(id) {
        return kept_apart(ix, l, id);
    }
    now["parent"].as_str().is_some_and(|p| {
        l.left.contains_key(p)
            || l.parked.contains_key(p)
            || (ix.sets.contains_key(p) && kept_apart(ix, l, p))
    })
}

/// Takes in what waited (`parked`) and no longer needs to: sets first, each once what
/// it is under is here, then items. Whether the index changed.
fn unpark(ix: &mut Index, top: &str, me: &str, l: &mut Link) -> bool {
    l.turn += 1;
    let mut changed = false;
    loop {
        let ready: Vec<String> = l
            .parked
            .iter()
            .filter(|(id, p)| {
                let r = &p["r"];
                !l.left.contains_key(*id)
                    && match r["k"].as_str() {
                        Some("set") => !set_apart_but(ix, l, id, &r["now"]),
                        _ => taken_here(ix, top, l, id, &r["now"]),
                    }
            })
            .map(|(id, _)| id.clone())
            .collect();
        if ready.is_empty() {
            return changed;
        }
        // (Sets before items: an item is taken once its set is here.)
        let sets: Vec<&String> = ready
            .iter()
            .filter(|id| l.parked[*id]["r"]["k"] == "set")
            .collect();
        let now: Vec<String> = if sets.is_empty() {
            ready.clone()
        } else {
            sets.into_iter().cloned().collect()
        };
        for id in now {
            let Some(p) = l.parked.remove(&id) else {
                continue;
            };
            let from = p["from"].as_str().unwrap_or("").to_owned();
            changed |= take_one(ix, top, me, l, &from, &p["r"], true).unwrap_or(false);
        }
    }
}

/// As [`set_apart`], a set waiting itself not counted as waited for.
fn set_apart_but(ix: &Index, l: &Link, id: &str, now: &Value) -> bool {
    if ix.sets.contains_key(id) {
        return kept_apart(ix, l, id);
    }
    now["parent"].as_str().is_some_and(|p| {
        l.left.contains_key(p)
            || (p != id && l.parked.contains_key(p))
            || (ix.sets.contains_key(p) && kept_apart(ix, l, p))
    })
}

/// Takes again what this campus left (`ids`: items, sets under the top, entries), as the
/// other campuses have it now. How many were.
fn rejoin(ix: &mut Index, top: &str, me: &str, l: &mut Link, ids: &[String]) -> usize {
    l.turn += 1;
    let mut n = 0;
    let mut todo: VecDeque<String> = ids.iter().cloned().collect();
    while let Some(id) = todo.pop_front() {
        let Some(kept) = l.left.remove(&id) else {
            continue;
        };
        n += 1;
        // (A media item taken out of a set here only was never said to be gone.)
        if kept["what"] != "set_item" {
            l.notes.push(json!({"k": "back", "id": id}));
        }
        match kept["what"].as_str().unwrap_or("") {
            "set_item" => {
                let (Some(s), Some(item)) = (kept["set"].as_str(), kept["item"].as_str()) else {
                    continue;
                };
                let (Some(set), Some(agreed)) = (ix.sets.get(s), l.sets.get(s)) else {
                    continue;
                };
                // (In the set again, where the others have it now.)
                let mut v = set_json(set);
                put_media(&mut v, agreed, item);
                put_set(ix, s, &v, top);
            }
            "item" => {
                if !ix.items.contains_key(&id) && ix.trash.contains_key(&id) {
                    let _ = ix.restore(&id);
                }
                if let Some(p) = l.parked.remove(&id) {
                    let r = &p["r"];
                    put_item(ix, l, &id, r);
                    l.base.insert(id.clone(), hash(&r["now"]));
                }
            }
            "folder" => {
                let Some(s) = kept["set"].as_str().map(str::to_owned) else {
                    continue;
                };
                let (Some(set), Some(agreed)) = (ix.sets.get(&s), l.sets.get(&s)) else {
                    continue;
                };
                // (As the others have it now, with what is still where the delete put
                // it, and the media items that left the set with it.)
                let mut v = set_json(set);
                let at = where_now(&v);
                let still = |m: &str| {
                    let w = &kept["members"][m];
                    !w.is_null() && at.get(m) == Some(w)
                };
                // (What the others put into it since is a level up here: in it again.)
                let theirs = strs(&agreed["layout"][&id]);
                let pull = |m: &str| {
                    still(m) || (kept["members"][m].is_null() && theirs.iter().any(|x| x == m))
                };
                restore(&mut v, agreed, &id, &pull, &strs(&kept["out"]));
                put_set(ix, &s, &v, top);
            }
            "entry" => {
                let Some(s) = kept["set"].as_str().map(str::to_owned) else {
                    continue;
                };
                let (Some(set), Some(agreed)) = (ix.sets.get(&s), l.sets.get(&s)) else {
                    continue;
                };
                let v = shared(
                    set_json(set),
                    Some(agreed),
                    &|x| x == id,
                    &|_| false,
                    &|_| false,
                    &Folders {
                        still: &|_, _| true,
                        back: &|_| Vec::new(),
                        took: &|_| false,
                    },
                );
                put_set(ix, &s, &v, top);
            }
            _ => {
                // The set as it waits, then under its parent again; the sets deleted
                // with it come too.
                let Some(p) = l.parked.remove(&id) else {
                    continue;
                };
                let from = p["from"].as_str().unwrap_or("").to_owned();
                take_one(ix, top, me, l, &from, &p["r"], true);
                if let Some(pid) = p["r"]["now"]["parent"].as_str()
                    && let (Some(set), Some(agreed)) = (ix.sets.get(pid), l.sets.get(pid))
                {
                    let v = shared(
                        set_json(set),
                        Some(agreed),
                        &|x| x == id,
                        &|_| false,
                        &|_| false,
                        &Folders {
                            still: &|_, _| true,
                            back: &|_| Vec::new(),
                            took: &|_| false,
                        },
                    );
                    let v = held(v, None, l, pid);
                    put_set(ix, pid, &v, top);
                }
                todo.extend(
                    l.left
                        .iter()
                        .filter(|(c, k)| {
                            k["what"] == "set" && l.parked[*c]["r"]["now"]["parent"] == id.as_str()
                        })
                        .map(|(c, _)| c.clone()),
                );
            }
        }
    }
    if n > 0 {
        unpark(ix, top, me, l);
    }
    n
}

/// Item `id` as change `r` says (`now`, and its file's `name` and the set's `folder` for
/// one new here): one new here (or put back from the trash) comes in as an entry whose
/// file isn't here yet; new bytes are fetched.
fn put_item(ix: &mut Index, l: &mut Link, id: &str, r: &Value) {
    let now = &r["now"];
    let sha = now["sha256"].as_str().map(str::to_owned);
    if !ix.items.contains_key(id) && ix.trash.contains_key(id) && ix.restore(id).is_err() {
        ix.trash.remove(id);
    }
    let (mut e, new) = match ix.take(id) {
        Some(e) => (e, false),
        None => {
            let path = new_path(
                ix,
                r["folder"].as_str().unwrap_or(""),
                r["name"].as_str().unwrap_or(""),
            );
            let mut e = Entry::new(id.to_owned(), path, 0, 0);
            e.away = true;
            (e, true)
        }
    };
    let bytes = e.sha256 != sha;
    if bytes {
        e.sha256 = sha.clone();
        // (A file here keeps its size until its new bytes are in place: a look at the
        // folder meanwhile sees it as it is.)
        if e.away {
            e.size = now["size"].as_u64().unwrap_or(0);
        }
    }
    e.title = now["title"].as_str().unwrap_or("").to_owned();
    e.tags = now["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(str::to_owned))
        .collect();
    if let Some(k) = now["kind"].as_str() {
        e.kind = k.to_owned();
    }
    e.attached_to = now["attached_to"].as_str().map(str::to_owned);
    e.role = now["role"].as_str().unwrap_or("").to_owned();
    // (Held to the limits programs' data has here: one past them could leave the index
    // unreadable.)
    e.data = now["data"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(h, d)| {
            h.len() <= index::MAX_HOLDER_NAME
                && crate::filekinds::depth(d) <= index::MAX_DATA_DEPTH
                && d.to_string().len() <= index::MAX_DATA
        })
        .take(index::MAX_DATA_HOLDERS)
        .map(|(h, d)| (h.clone(), d.to_string()))
        .collect();
    let theirs = now["font"].as_object().map(|f| index::FontNames {
        family: f["family"].as_str().unwrap_or("").to_owned(),
        style: f["style"].as_str().unwrap_or("").to_owned(),
        weight: f["weight"].as_u64().unwrap_or(400).min(1000) as u16,
    });
    // (A font the other campus has no names for keeps those its file here gave: they go
    // back to it with the next change sent.)
    e.font = match theirs {
        None if e.kind == "font" && !bytes => e.font.take(),
        theirs => theirs,
    };
    ix.put(e);
    if new {
        ix.note("added", id);
    } else {
        ix.note_with("changed", id, bytes.then(|| json!({"hash": true})));
    }
    match sha {
        Some(sha) if bytes => {
            l.fetch.insert(
                id.to_owned(),
                Fetch {
                    sha256: sha,
                    why: String::new(),
                },
            );
        }
        _ => {}
    }
}

/// A library path for a new item's file `name` in folder `folder` (the synced set's
/// name), free on disk and in the index. Never in the library's exports (an item there
/// would stay here): a set named so comes into `Exports (synced)`.
fn new_path(ix: &Index, folder: &str, name: &str) -> String {
    // (As the library's own names: one every system can make, not hidden, not an indexed
    // folder's `@NAME`.)
    let clean = |s: &str| -> String {
        let s: String = s
            .chars()
            .map(|c| {
                if c.is_control()
                    || matches!(c, '/' | '\\' | ':' | '?' | '*' | '|' | '"' | '<' | '>')
                {
                    '_'
                } else {
                    c
                }
            })
            .take(120)
            .collect();
        let s = s
            .trim_start_matches(['.', '@', ' '])
            .trim_end_matches(['.', ' '])
            .to_owned();
        if s.is_empty() || !idn_common::fsutil::safe_name(&s) {
            "item".to_owned()
        } else {
            s
        }
    };
    let mut folder = clean(folder);
    if folder.eq_ignore_ascii_case(index::EXPORTS) {
        folder.push_str(" (synced)");
    }
    let name = clean(name);
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    (1..)
        .map(|n| match n {
            1 => format!("{folder}/{name}"),
            n => format!("{folder}/{stem} ({n}){ext}"),
        })
        .find(|p| ix.by_path(p).is_none() && ix.full(p).is_none_or(|f| !f.exists()))
        .expect("a free name")
}

/// The file `part` (checked: its SHA-256 is `sha`) put in place as item `id`'s file, a
/// font's names `font` as read from it (those the other campus sent kept when it reads
/// none). `Ok(false)`: the item has other bytes now (or is gone).
fn place_file(
    ix: &mut Index,
    id: &str,
    sha: &str,
    part: &Path,
    font: Option<index::FontNames>,
) -> Result<bool, String> {
    let Some(e) = ix.items.get(id) else {
        return Ok(false);
    };
    if e.sha256.as_deref() != Some(sha) {
        return Ok(false);
    }
    if !ix.may_write(&e.path) {
        return Err(
            "its indexed folder is read-only to the library (its write switch is off)".into(),
        );
    }
    let to = ix.full(&e.path).ok_or("its folder is no longer indexed")?;
    if !e.away && to.is_file() {
        // New bytes for a file that is here: the bytes it had kept as a version, as a
        // replace made here keeps them. (Its SHA-256 is the new one's already: put by
        // for the moment, so the bytes here aren't taken for those.)
        let kind = e.kind.clone();
        ix.items.get_mut(id).expect("there").sha256 = None;
        if let Err(x) = ix.replace_file(id, part, sha, BY) {
            ix.items.get_mut(id).expect("there").sha256 = Some(sha.to_owned());
            return Err(x);
        }
        if kind == "font" && font.is_some() {
            ix.items.get_mut(id).expect("there").font = font;
        }
        ix.note_with("changed", id, Some(json!({"state": "local"})));
        return Ok(true);
    }
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d).map_err(|x| x.to_string())?;
    }
    // (A file open for playing can't be replaced on some systems: tried again later. On
    // another disk than the library's own folder, where a rename can't go: copied beside
    // it first, then renamed in.)
    if std::fs::rename(part, &to).is_err() {
        // (Hidden: a look at the folder meanwhile doesn't take it for a new file.)
        let name = to.file_name().unwrap_or_default().to_string_lossy();
        let beside = to.with_file_name(format!(".{name}.part"));
        let moved = std::fs::copy(part, &beside).and_then(|_| std::fs::rename(&beside, &to));
        if let Err(x) = moved {
            let _ = std::fs::remove_file(&beside);
            return Err(format!("{}: {x}", to.display()));
        }
        let _ = std::fs::remove_file(part);
    }
    let m = std::fs::metadata(&to).map_err(|x| x.to_string())?;
    let e = ix.items.get_mut(id).expect("there");
    e.size = m.len();
    e.mtime = index::mtime_of(&m);
    e.away = false;
    if e.kind == "font" && font.is_some() {
        e.font = font;
    }
    ix.note_with("changed", id, Some(json!({"state": "local"})));
    Ok(true)
}

/// Item `id` into the trash as another campus did (`into`: merged into that item, an
/// alias of it from now on). One whose file isn't here just leaves.
fn trash(ix: &mut Index, id: &str, into: Option<&str>) -> Result<(), String> {
    let away = ix.items.get(id).is_some_and(|e| e.away);
    if away {
        ix.take(id);
        ix.note("removed", id);
    } else {
        ix.move_to_trash(id, BY, if into.is_some() { "merged" } else { "removed" })?;
    }
    if let Some(to) = into {
        if let Some(t) = ix.trash.get_mut(id) {
            t.merged = Some(json!({"into": to}));
        }
        for ids in ix.marks.values_mut() {
            if ids.remove(id) {
                ids.insert(to.to_owned());
            }
        }
        ix.put_alias(id, to);
    }
    Ok(())
}

/// Set `id` as `v` says ([`set_json`]); one new here goes at the top level, or under its
/// parent.
fn put_set(ix: &mut Index, id: &str, v: &Value, top: &str) -> bool {
    let strings = |k: &str| -> Vec<String> {
        v[k].as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().filter(|i| index::is_id(i)).map(str::to_owned))
            .collect()
    };
    let new = !ix.sets.contains_key(id);
    if new && ix.sets.len() >= index::MAX_SETS {
        idn_open_protocol::log::log(&format!(
            "library: sync: set {id} not taken in: the library has {} sets, the most it keeps",
            index::MAX_SETS
        ));
        return false;
    }
    let rev = ix.sets.get(id).map_or(0, |s| s.rev) + 1;
    let old = ix.sets.get(id).cloned();
    let parent = if id == top {
        None
    } else {
        v["parent"]
            .as_str()
            .filter(|i| index::is_id(i))
            .map(str::to_owned)
    };
    // (The limits a set made here keeps.)
    let items = strings("items");
    let deep = parent
        .as_deref()
        .is_some_and(|p| ix.set_depth(p) + 1 > index::MAX_SET_DEPTH);
    let entries: BTreeMap<String, index::SetEntry> = v["entries"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| index::is_id(k))
        .filter_map(|(k, e)| {
            let mut e = index::SetEntry::from_json(e)?;
            e.id.clone_from(k);
            // (Its count here: on from what it was when it differs.)
            let was = ix.sets.get(id).and_then(|s| s.entries.get(k));
            e.rev = match was {
                Some(w) if entry_json(w) == entry_json(&e) => w.rev,
                Some(w) => w.rev + 1,
                None => 1,
            };
            Some((k.clone(), e))
        })
        .collect();
    let folders: BTreeMap<String, index::SetFolder> = v["folders"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| index::is_id(k))
        .filter_map(|(k, f)| {
            let mut f = index::SetFolder::from_json(f)?;
            f.id.clone_from(k);
            Some((k.clone(), f))
        })
        .collect();
    let layout: BTreeMap<String, Vec<String>> = v["layout"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.is_empty() || index::is_id(k))
        .map(|(k, l)| {
            let ids = l
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().filter(|i| index::is_id(i)).map(str::to_owned))
                .collect();
            (k.clone(), ids)
        })
        .collect();
    if items.len() + entries.len() > index::MAX_SET_ITEMS
        || folders.len() > index::MAX_SET_FOLDERS
        || deep
    {
        idn_open_protocol::log::log(&format!(
            "library: sync: set {id} not taken in: more than {} items or {} levels deep",
            index::MAX_SET_ITEMS,
            index::MAX_SET_DEPTH
        ));
        return false;
    }
    ix.sets.insert(
        id.to_owned(),
        Set {
            id: id.to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            parent: parent.clone(),
            holder: v["holder"].as_str().map(str::to_owned),
            items,
            children: strings("children"),
            rights: index::Rights::from_json(&v["rights"]),
            rev,
            entries,
            folders,
            layout,
            // (A set of media items alone has no layout of its own to be newer.)
            layout_at: v["layout_at"].as_u64().unwrap_or(0),
            layout_by: old.as_ref().and_then(|o| o.layout_by.clone()),
            placed: times(&v["placed"]),
            ordered: times(&v["ordered"]),
        },
    );
    if let Some(s) = ix.sets.get_mut(id) {
        // (Whatever the place gave: every item, entry and folder once in the layout; a
        // layout given holds the items' order too.)
        if !v["layout"].is_null() {
            s.items_follow_layout();
        }
        s.settle();
    }
    // A set that was here: what changed of its entries and layout told as a change made
    // here tells it (an entry that came in beside one changed here too is among those
    // added, said as a conflict, for whoever picks). A new one is fetched whole.
    let told = old.as_ref().zip(ix.sets.get(id)).map(|(o, s)| {
        let added: Vec<String> = s
            .entries
            .keys()
            .filter(|k| !o.entries.contains_key(*k))
            .cloned()
            .collect();
        let removed: Vec<String> = o
            .entries
            .keys()
            .filter(|k| !s.entries.contains_key(*k))
            .cloned()
            .collect();
        let changed: Vec<String> = s
            .entries
            .iter()
            .filter(|(k, e)| o.entries.get(*k).is_some_and(|w| w != *e))
            .map(|(k, _)| k.clone())
            .collect();
        (added, removed, changed, crate::sets::layout_between(o, s))
    });
    if let Some((added, removed, changed, layout)) = told {
        if !(added.is_empty() && removed.is_empty() && changed.is_empty()) {
            ix.set_tell_entries(id, rev, &added, &removed, &changed);
        }
        if !layout.is_empty() {
            ix.set_tell_layout(id, rev, layout);
        }
    }
    if parent.is_none() && !ix.top_sets.iter().any(|t| t == id) {
        ix.top_sets.push(id.to_owned());
    }
    let what = if new { "made" } else { "synced" };
    ix.note_with("set_changed", id, Some(json!({"what": what, "rev": rev})));
    true
}

/// Whether item `id` is used here beyond synced set `top`: held in use here (a mark of
/// this campus's), in a set here outside `top`, or with an item attached to it that
/// `top`'s sync never agreed (one added here).
fn used_here(ix: &Index, top: &str, l: &Link, id: &str) -> bool {
    ix.holders(id).iter().any(|h| !h.contains('@'))
        || ix.sets.values().any(|s| {
            (s.items.iter().any(|i| i == id)
                || s.entries.values().any(|e| e.item.as_deref() == Some(id)))
                && !under_top(ix, top, &s.id)
        })
        || ix
            .items
            .values()
            .any(|e| e.attached_to.as_deref() == Some(id) && !l.base.contains_key(&e.id))
}

/// Whether set `id` is synced set `top` or under it here.
fn under_top(ix: &Index, top: &str, id: &str) -> bool {
    let mut at = id;
    for _ in 0..=index::MAX_SET_DEPTH {
        if at == top {
            return true;
        }
        match ix.sets.get(at).and_then(|s| s.parent.as_deref()) {
            Some(p) => at = p,
            None => return false,
        }
    }
    false
}

/// Each set of synced set `top`'s tree listed only under the parent it names (its
/// `parent`), worked out the same way at every campus: a set two campuses moved at once,
/// each under another set, merges to one parent, and the other no longer lists it. A set
/// is taken out of a list only when the parent it names is in the tree here (so it is
/// never left out of the tree); one its parent doesn't list goes at the end of that
/// parent's sets (several: in id order). Neither is listed at the top level, and the
/// synced top itself under no set. A set kept apart here is left as it is. Each parent
/// changed raises its `rev`, told as `order`. Whether anything changed.
fn one_parent(ix: &mut Index, top: &str, l: &Link) -> bool {
    let tree: BTreeSet<String> = descendants(ix, top).into_iter().collect();
    let mut under: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, s) in ix.sets.iter() {
        if let Some(p) = s.parent.as_deref() {
            under.entry(p).or_default().push(id);
        }
    }
    // (Where set `c` belongs, when that is a set of the tree.)
    let named = |c: &str| {
        ix.sets
            .get(c)
            .and_then(|s| s.parent.as_deref())
            .filter(|q| tree.contains(*q))
    };
    let mut fix: Vec<(String, Vec<String>)> = Vec::new();
    for p in &tree {
        let Some(set) = ix.sets.get(p) else { continue };
        if kept_apart(ix, l, p) {
            continue;
        }
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut ch: Vec<String> = set
            .children
            .iter()
            .filter(|c| {
                seen.insert(c.as_str())
                    && (named(c.as_str()).is_none_or(|q| q == p.as_str()) || kept_apart(ix, l, c))
            })
            .cloned()
            .collect();
        for c in under.get(p.as_str()).into_iter().flatten() {
            if !ch.iter().any(|x| x.as_str() == *c) && !kept_apart(ix, l, c) {
                ch.push((*c).to_owned());
            }
        }
        if ch != set.children {
            fix.push((p.clone(), ch));
        }
    }
    // (The synced top at the top level: no set lists it.)
    if ix.sets.get(top).is_some_and(|t| t.parent.is_none()) {
        for (id, s) in ix.sets.iter() {
            if s.children.iter().any(|c| c == top) && !fix.iter().any(|(f, _)| f == id) {
                let ch = s.children.iter().filter(|c| *c != top).cloned().collect();
                fix.push((id.clone(), ch));
            }
        }
    }
    // (A set of the tree that names a parent in it is not at the top level.)
    let not_top: Vec<String> = ix
        .top_sets
        .iter()
        .filter(|t| *t != top && named(t.as_str()).is_some() && !kept_apart(ix, l, t))
        .cloned()
        .collect();
    let mut changed = !not_top.is_empty();
    ix.top_sets.retain(|t| !not_top.contains(t));
    for (p, ch) in fix {
        let Some((s, _)) = ix.sets.edit(&p) else {
            continue;
        };
        s.children.clone_from(&ch);
        s.rev += 1;
        let rev = s.rev;
        ix.note_with(
            "set_changed",
            &p,
            Some(json!({"what": "order", "rev": rev, "children": ch})),
        );
        changed = true;
    }
    changed
}

/// Set `id` deleted as another campus did (its items stay). Whether it was here.
fn drop_set(ix: &mut Index, id: &str) -> bool {
    let Some(s) = ix.sets.remove(id) else {
        return false;
    };
    ix.top_sets.retain(|t| t != id);
    if let Some(p) = s.parent.and_then(|p| ix.sets.get_mut(&p)) {
        p.children.retain(|c| c != id);
    }
    ix.note_with(
        "set_changed",
        id,
        Some(json!({"what": "deleted", "rev": s.rev + 1})),
    );
    true
}

/// Keeps set state `v` in set `id`'s few last states.
fn remember(l: &mut Link, id: &str, v: &Value) {
    let h = l.hist.entry(id.to_owned()).or_default();
    if !h.contains(v) {
        h.push_back(v.clone());
        // (Of a large set fewer are kept: each is the whole set.)
        let most = if encode(v).len() > HIST_LARGE { 2 } else { 8 };
        while h.len() > most {
            h.pop_front();
        }
    }
}

/// A set holding at least this many entries and items has its earlier states kept in
/// the state file as what differs from the agreed one ([`hist_kept`]).
const HIST_BY_CHANGE_FROM: usize = 200;

/// The key of an earlier state kept as what differs from the agreed one (`true`: the
/// agreed one itself). Never a field of a set's state.
const HIST_AS_CHANGE: &str = "~from_agreed";

/// A link's earlier set states as the state file keeps them: those of a large set not
/// whole, each as what differs from the set's agreed state, so the file holds the set
/// once. [`hist_read`] makes each whole again.
fn hist_kept(l: &Link) -> Value {
    let kept: Map<String, Value> = l
        .hist
        .iter()
        .map(|(id, h)| {
            let agreed = l.sets.get(id);
            let states: Vec<Value> = h
                .iter()
                .map(|v| {
                    let n = v["entries"].as_object().map_or(0, Map::len)
                        + v["items"].as_array().map_or(0, Vec::len);
                    match agreed {
                        Some(a) if a == v => json!({HIST_AS_CHANGE: true}),
                        Some(a) if n >= HIST_BY_CHANGE_FROM => {
                            json!({HIST_AS_CHANGE: changes(a, v)})
                        }
                        _ => v.clone(),
                    }
                })
                .collect();
            (id.clone(), Value::Array(states))
        })
        .collect();
    Value::Object(kept)
}

/// An earlier set state read from the state file, `agreed` being the set's agreed state
/// there ([`hist_kept`]).
fn hist_read(agreed: &Value, v: Value) -> Value {
    match v.get(HIST_AS_CHANGE) {
        Some(Value::Bool(true)) => agreed.clone(),
        Some(d) => changed(agreed, d),
        None => v,
    }
}

/// Where two versions of a set started from, when that isn't known: `b`'s fields, and the
/// items and child sets both have (none taken as removed).
fn common(a: &Value, b: &Value) -> Value {
    let mut out = b.clone();
    for k in ["items", "children"] {
        let mine: Vec<&Value> = a[k]
            .as_array()
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        let both: Vec<Value> = b[k]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|x| mine.contains(x))
            .cloned()
            .collect();
        out[k] = Value::Array(both);
    }
    for k in ["name", "parent", "holder", "rights"] {
        if a[k] != b[k] {
            out[k] = Value::Null;
        }
    }
    // Entries and folders: those both have alike. The layout: what both have in a list.
    for k in ["entries", "folders"] {
        let both: Map<String, Value> = b[k]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(id, x)| a[k].get(id.as_str()) == Some(*x))
            .map(|(id, x)| (id.clone(), x.clone()))
            .collect();
        if !a[k].is_null() || !b[k].is_null() {
            out[k] = Value::Object(both);
        }
    }
    if !b["layout"].is_null() {
        let mine = placed(a);
        let mut layout = lists(b);
        for l in layout.values_mut() {
            l.retain(|x| mine.contains(x));
        }
        out["layout"] = json!(layout);
        out["layout_at"] = json!(0);
        out["placed"] = json!({});
        out["ordered"] = json!({});
    }
    out
}

/// Times by id, as a set's state carries them (`placed`, `ordered`).
fn times(v: &Value) -> BTreeMap<String, u64> {
    v.as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.is_empty() || index::is_id(k))
        .filter_map(|(k, t)| Some((k.clone(), t.as_u64()?)))
        .collect()
}

/// A set's layout as sync carries it: its lists by folder (`""`: its top). One without
/// (media items alone): its items as its top's list.
fn lists(v: &Value) -> BTreeMap<String, Vec<String>> {
    let ids = |l: &Value| -> Vec<String> {
        l.as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect()
    };
    match v["layout"].as_object() {
        Some(m) => m.iter().map(|(k, l)| (k.clone(), ids(l))).collect(),
        None => [(String::new(), ids(&v["items"]))].into(),
    }
}

/// Every id a set's layout places.
fn placed(v: &Value) -> BTreeSet<String> {
    lists(v).into_values().flatten().collect()
}

/// The folder (`""`: the top) whose list of `layout` holds `id`.
fn list_of<'a>(layout: &'a BTreeMap<String, Vec<String>>, id: &str) -> Option<&'a str> {
    layout
        .iter()
        .find(|(_, l)| l.iter().any(|x| x == id))
        .map(|(k, _)| k.as_str())
}

/// Whether two entries as sync takes them along are alike but for their `changed` (the
/// time each campus stamped on its change).
fn alike(a: &Value, b: &Value) -> bool {
    let (Some(x), Some(y)) = (a.as_object(), b.as_object()) else {
        return a == b;
    };
    let n = |m: &Map<String, Value>| m.len() - usize::from(m.contains_key("changed"));
    n(x) == n(y) && x.iter().all(|(k, v)| k == "changed" || y.get(k) == Some(v))
}

/// The entries of `mine` and `theirs` as one, from where both started (`base`): one that
/// only one side changed, added or took away is as that side has it. One both changed,
/// each its own way, is kept twice: `theirs` under its id, `mine` beside it under an id
/// made from both (the same at every campus), saying whose second it is (`conflict_of`).
/// One a side took away and the other changed stays, as changed. One both changed the same
/// way is kept once, with the later `changed`; the times never make a second nor its id.
/// The merged entries, and the seconds made (each with the entry it stands beside).
fn merge_entries(
    base: &Value,
    mine: &Value,
    theirs: &Value,
) -> (Map<String, Value>, Vec<(String, String)>) {
    use sha2::{Digest, Sha256};
    let ids: BTreeSet<&String> = [base, mine, theirs]
        .iter()
        .filter_map(|v| v["entries"].as_object())
        .flat_map(|m| m.keys())
        .collect();
    let mut out = Map::new();
    let mut seconds = Vec::new();
    // (When the choice that last settled entry `first` in set state `v` was made; 0 never.)
    let chose = |v: &Value, first: &str| v["entries"][first]["chosen_at"].as_u64().unwrap_or(0);
    // Whether second `e`, which side `has` holds and the other never had, was settled by a
    // choice the other side made since: of its first there, a newer one.
    let settled = |e: &Value, has: &Value, other: &Value| {
        e["conflict_of"]
            .as_str()
            .is_some_and(|f| chose(other, f) > chose(has, f))
    };
    for id in ids {
        let of = |v: &Value| v["entries"].get(id.as_str()).cloned();
        let (b, m, t) = (of(base), of(mine), of(theirs));
        // A second one side holds and neither held when both last agreed (it came to one
        // side by a merge, or the choice was made before the pair was agreed), settled by
        // a choice at the other side: gone, as the choice says.
        if b.is_none() {
            match (&m, &t) {
                (Some(e), None) if settled(e, mine, theirs) => continue,
                (None, Some(e)) if settled(e, theirs, mine) => continue,
                _ => {}
            }
        }
        let chosen = |e: &Option<Value>| {
            e.as_ref()
                .map_or(0, |e| e["chosen_at"].as_u64().unwrap_or(0))
        };
        // (Alike but for when each was changed: the same change made at two campuses is
        // one change, kept at the later of its two times.)
        let same = |x: &Option<Value>, y: &Option<Value>| match (x, y) {
            (Some(x), Some(y)) => alike(x, y),
            (x, y) => x.is_none() && y.is_none(),
        };
        let time = |e: &Option<Value>| e.as_ref().map_or(0, |e| e["changed"].as_u64().unwrap_or(0));
        let one = if same(&m, &t) {
            let at = time(&m).max(time(&t));
            t.map(|mut e| {
                if at != 0 {
                    e["changed"] = json!(at);
                }
                e
            })
        } else if same(&m, &b) {
            t
        } else if same(&t, &b) {
            m
        } else if chosen(&m) != chosen(&t) && m.is_some() && t.is_some() {
            // (A choice between two made at one campus, or at both: the newer holds.)
            if chosen(&m) > chosen(&t) { m } else { t }
        } else {
            match (m, t) {
                (Some(m), Some(t)) => {
                    // (Made from the content only, never the time a campus stamped on it.)
                    let mut plain = m.clone();
                    if let Some(p) = plain.as_object_mut() {
                        p.remove("changed");
                    }
                    let second = idn_common::hex::hex(
                        &Sha256::digest(format!("{id}{}", canonical(&plain)).as_bytes())[..8],
                    );
                    let mut m = m;
                    m["id"] = json!(second);
                    m["conflict_of"] = json!(id);
                    out.insert(second.clone(), m);
                    seconds.push((second, id.clone()));
                    Some(t)
                }
                (m, t) => m.or(t),
            }
        };
        if let Some(e) = one {
            out.insert(id.clone(), e);
        }
    }
    (out, seconds)
}

/// The folders and layout of `mine` and `theirs` as one, thing by thing, for the entries
/// and items `out` holds: a folder both have is as the side that changed it last has it;
/// one a side took away since `base` stays away unless the other changed it or put
/// something in it since. Each thing is in the list the side that put it last has it in
/// (the top when that folder is gone); two moves that would put a folder under itself:
/// the older undone. Each list's order is the one given last, what it doesn't name
/// following in the other side's order. `theirs` holds where both are as new. Into `out`
/// (`folders`, `layout`, `placed`, `ordered`, `layout_at`).
fn merge_layout(out: &mut Value, base: &Value, mine: &Value, theirs: &Value) {
    let at = |v: &Value| v["layout_at"].as_u64().unwrap_or(0);
    let time = |v: &Value, k: &str, id: &str| v[k][id].as_u64().unwrap_or_else(|| at(v));
    let changed = |v: &Value, id: &str| {
        v["folders"][id]["changed"]
            .as_u64()
            .unwrap_or_else(|| at(v))
    };
    let folder = |v: &Value, id: &str| v["folders"].get(id).filter(|f| f.is_object()).cloned();
    let (lm, lt, lb) = (lists(mine), lists(theirs), lists(base));

    // The folders.
    let ids: BTreeSet<String> = [mine, theirs]
        .iter()
        .filter_map(|v| v["folders"].as_object())
        .flat_map(|m| m.keys().cloned())
        .collect();
    let mut folders: Map<String, Value> = Map::new();
    for id in &ids {
        let one = match (folder(mine, id), folder(theirs, id)) {
            (Some(m), Some(t)) => Some(if changed(mine, id) > changed(theirs, id) {
                m
            } else {
                t
            }),
            (m, t) => {
                let (has, v, l) = if m.is_some() {
                    (m, mine, &lm)
                } else {
                    (t, theirs, &lt)
                };
                // (One the other side took away: kept only when changed, or given
                // something, since both agreed.)
                let was = folder(base, id);
                let same = |a: &Option<Value>, b: &Option<Value>| {
                    let f = |x: &Option<Value>| {
                        x.as_ref().map(|x| (x["name"].clone(), x["data"].clone()))
                    };
                    f(a) == f(b)
                };
                let given = l.get(id).is_some_and(|now| {
                    now.iter()
                        .any(|x| !lb.get(id).is_some_and(|b| b.contains(x)))
                });
                (was.is_none()
                    || !same(&has, &was)
                    || given
                    || time(v, "placed", id) > time(base, "placed", id))
                .then_some(has)
                .flatten()
            }
        };
        if let Some(f) = one {
            folders.insert(id.clone(), f);
        }
    }

    // Where each thing is: the entries and items of the merged set, and its folders.
    let things: Vec<String> = out["entries"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys().cloned())
        .chain(strs(&out["items"]))
        .chain(folders.keys().cloned())
        .collect();
    let mut place: BTreeMap<String, (String, u64)> = BTreeMap::new();
    for id in &things {
        let (m, t) = (list_of(&lm, id), list_of(&lt, id));
        let (to, when) = match (m, t) {
            (Some(m), Some(t)) if m == t => {
                (t, time(mine, "placed", id).max(time(theirs, "placed", id)))
            }
            (Some(m), Some(t)) => {
                if time(mine, "placed", id) > time(theirs, "placed", id) {
                    (m, time(mine, "placed", id))
                } else {
                    (t, time(theirs, "placed", id))
                }
            }
            (Some(m), None) => (m, time(mine, "placed", id)),
            (None, Some(t)) => (t, time(theirs, "placed", id)),
            (None, None) => ("", at(mine).max(at(theirs))),
        };
        let to = if to.is_empty() || (folders.contains_key(to) && to != id) {
            to
        } else {
            ""
        };
        place.insert(id.clone(), (to.to_owned(), when));
    }
    // A folder under itself: of the moves that make the ring, the oldest undone (back
    // where it was, or to the top).
    for _ in 0..=index::MAX_SET_FOLDERS {
        let ring = folders.keys().find_map(|f| {
            let mut seen = vec![f.clone()];
            let mut cur = place.get(f)?.0.clone();
            while !cur.is_empty() {
                if cur == *f {
                    return Some(seen);
                }
                if seen.contains(&cur) || seen.len() > index::MAX_SET_FOLDERS {
                    return None;
                }
                seen.push(cur.clone());
                cur = place.get(&cur)?.0.clone();
            }
            None
        });
        let Some(ring) = ring else { break };
        let oldest = ring
            .iter()
            .min_by_key(|f| (place[*f].1, (*f).clone()))
            .expect("not empty")
            .clone();
        let back = list_of(&lb, &oldest)
            .filter(|b| folders.contains_key(*b) && !ring.iter().any(|r| r == b))
            .unwrap_or("")
            .to_owned();
        place.get_mut(&oldest).expect("placed").0 = back;
    }

    // Each list's order.
    let mut layout: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut ordered: BTreeMap<String, u64> = BTreeMap::new();
    let empty: Vec<String> = Vec::new();
    for list in std::iter::once(String::new()).chain(folders.keys().cloned()) {
        let mut members: BTreeSet<&String> = place
            .iter()
            .filter(|(_, (to, _))| *to == list)
            .map(|(id, _)| id)
            .collect();
        let (m, t) = (lm.get(&list), lt.get(&list));
        let (tm, tt) = (time(mine, "ordered", &list), time(theirs, "ordered", &list));
        let (first, then, when) = match (m, t) {
            (Some(m), Some(t)) if tm > tt => (m, t, tm),
            (Some(m), Some(t)) => (t, m, tt.max(if m == t { tm } else { 0 })),
            (Some(m), None) => (m, &empty, tm),
            (None, Some(t)) => (t, &empty, tt),
            (None, None) => (&empty, &empty, at(mine).max(at(theirs))),
        };
        let mut l: Vec<String> = Vec::with_capacity(members.len());
        for id in first.iter().chain(then) {
            if members.remove(id) {
                l.push(id.clone());
            }
        }
        l.extend(members.into_iter().cloned());
        layout.insert(list.clone(), l);
        ordered.insert(list, when);
    }
    for (id, f) in &mut folders {
        let to = &place[id].0;
        f["parent"] = if to.is_empty() {
            Value::Null
        } else {
            json!(to)
        };
    }
    let placed: BTreeMap<&String, u64> = place.iter().map(|(id, (_, t))| (id, *t)).collect();
    let newest = placed
        .values()
        .chain(ordered.values())
        .copied()
        .chain(folders.values().filter_map(|f| f["changed"].as_u64()))
        .chain([at(mine), at(theirs)])
        .max()
        .unwrap_or(0);
    out["folders"] = Value::Object(folders);
    out["layout"] = json!(layout);
    out["placed"] = json!(placed);
    out["ordered"] = json!(ordered);
    out["layout_at"] = json!(newest);
}

/// Set `theirs` with what this campus changed since `base` (`mine`): its name and place
/// if changed here, items and child sets added here added, removed here removed.
fn merge_sets(base: &Value, mine: &Value, theirs: &Value) -> Value {
    let list = |v: &Value, k: &str| -> Vec<String> {
        v[k].as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect()
    };
    let mut out = theirs.clone();
    for k in ["name", "parent", "holder", "rights"] {
        if mine[k] != base[k] {
            out[k] = mine[k].clone();
        }
    }
    for k in ["items", "children"] {
        let (b, m, mut t) = (list(base, k), list(mine, k), list(theirs, k));
        t.retain(|x| !(b.contains(x) && !m.contains(x)));
        for x in m {
            if !b.contains(&x) && !t.contains(&x) {
                t.push(x);
            }
        }
        out[k] = json!(t);
    }
    if [base, mine, theirs]
        .iter()
        .all(|v| v["entries"].is_null() && v["folders"].is_null())
    {
        // (Media items alone, on every side: as sets always merged.)
        return out;
    }
    let (entries, seconds) = merge_entries(base, mine, theirs);
    out["entries"] = Value::Object(entries);
    merge_layout(&mut out, base, mine, theirs);
    // An entry kept twice: its second right after it, wherever it stands.
    if let Some(layout) = out["layout"].as_object_mut() {
        for (second, of) in seconds {
            for l in layout.values_mut().filter_map(Value::as_array_mut) {
                l.retain(|x| x.as_str() != Some(&second));
            }
            let at = layout
                .values_mut()
                .filter_map(Value::as_array_mut)
                .find_map(|l| {
                    let i = l.iter().position(|x| x.as_str() == Some(&of))?;
                    Some((l, i))
                });
            match at {
                Some((l, i)) => l.insert(i + 1, json!(second)),
                None => {
                    if let Some(top) = layout
                        .entry(String::new())
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                    {
                        top.push(json!(second));
                    }
                }
            }
        }
    }
    out
}

/// [`Link::gone`] as kept in the state: per id, per campus, [`Gone::to_json`].
fn gone_json(l: &Link) -> Value {
    let m: Map<String, Value> = l
        .gone
        .iter()
        .map(|(id, g)| {
            let g: Map<String, Value> = g.iter().map(|(c, x)| (c.clone(), x.to_json())).collect();
            (id.clone(), Value::Object(g))
        })
        .collect();
    Value::Object(m)
}

/// What stays here that other campuses no longer have, with those campuses.
fn far_gone(st: &State) -> BTreeMap<String, Value> {
    st.links
        .values()
        .flat_map(|l| {
            l.gone
                .keys()
                .filter_map(|id| Some((id.clone(), l.gone_at(id)?)))
        })
        .collect()
}

/// The campuses this one syncs with, and itself, by id: their names (`null` until said).
fn campus_names(st: &State) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = st
        .links
        .values()
        .flat_map(|l| l.far.iter().map(|(c, a)| (c.clone(), a["name"].clone())))
        .collect();
    out.insert(st.campus.clone(), json!(st.name));
    out
}

/// Holders' marks at the other campuses, as `HOLDER@CAMPUS` → ids.
fn far_marks(st: &State) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for l in st.links.values() {
        for (c, a) in &l.far {
            let campus = a["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(c);
            for (h, ids) in a["marks"].as_object().into_iter().flatten() {
                out.entry(format!("{h}@{campus}")).or_default().extend(
                    ids.as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|i| i.as_str().map(str::to_owned)),
                );
            }
        }
    }
    out
}

impl State {
    fn to_json(&self) -> Value {
        let links: Map<String, Value> = self
            .links
            .iter()
            .map(|(t, l)| {
                let fetch: Map<String, Value> = l
                    .fetch
                    .iter()
                    .map(|(id, f)| (id.clone(), json!({"sha256": f.sha256, "why": f.why})))
                    .collect();
                (
                    t.clone(),
                    json!({"mode": l.mode.name(), "next": l.next, "read": l.read,
                        "base": l.base, "sets": l.sets, "hist": hist_kept(l), "choices": l.choices,
                        "chose": l.chose,
                        "far": l.far,
                        "told": l.told, "files": l.files, "fetch": fetch, "missing": l.missing,
                        "local": l.local, "left": l.left, "own": l.own, "gone": gone_json(l),
                        "parked": l.parked, "out": l.out, "notes": l.notes, "ev": l.ev,
                        "del": l.del, "deleted": l.deleted,
                        "refuse": l.refuse, "need": l.need, "news": l.news}),
                )
            })
            .collect();
        json!({"campus": self.campus, "name": self.name, "index_in_hours": self.index_in_hours,
            "folder": self.folder, "on_demand": self.on_demand,
            "pins": self.pins.iter()
                .map(|(h, p)| (h.clone(), json!({"ids": p.ids, "sets": p.sets, "kinds": p.kinds})))
                .collect::<Map<String, Value>>(),
            "wanted": self.wanted, "links": links})
    }

    fn from_json(v: &Value) -> State {
        let map = |v: &Value| -> Map<String, Value> { v.as_object().cloned().unwrap_or_default() };
        let links = map(&v["links"])
            .into_iter()
            .map(|(t, l)| {
                let link = Link {
                    mode: l["mode"].as_str().and_then(Mode::of).unwrap_or_default(),
                    next: l["next"].as_u64().unwrap_or(0),
                    read: map(&l["read"])
                        .into_iter()
                        .filter_map(|(c, n)| Some((c, n.as_u64()?)))
                        .collect(),
                    base: map(&l["base"])
                        .into_iter()
                        .filter_map(|(i, h)| Some((i, h.as_str()?.to_owned())))
                        .collect(),
                    sets: map(&l["sets"]).into_iter().collect(),
                    hist: map(&l["hist"])
                        .into_iter()
                        .map(|(i, h)| {
                            let agreed = &l["sets"][&i];
                            let h = h.as_array().cloned().unwrap_or_default();
                            (i, h.into_iter().map(|v| hist_read(agreed, v)).collect())
                        })
                        .collect(),
                    choices: map(&l["choices"]).into_iter().collect(),
                    // (A state written before this was kept: none.)
                    chose: map(&l["chose"]).into_iter().collect(),
                    far: map(&l["far"]).into_iter().collect(),
                    told: l["told"].as_str().unwrap_or("").to_owned(),
                    files: l["files"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s.as_str().map(str::to_owned))
                        .collect(),
                    fetch: map(&l["fetch"])
                        .into_iter()
                        .map(|(id, f)| {
                            (
                                id,
                                Fetch {
                                    sha256: f["sha256"].as_str().unwrap_or("").to_owned(),
                                    why: f["why"].as_str().unwrap_or("").to_owned(),
                                },
                            )
                        })
                        .collect(),
                    missing: l["missing"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s.as_str().map(str::to_owned))
                        .collect(),
                    // (A set synced before deletes could stay local: they travel.)
                    local: l["local"] == true,
                    left: map(&l["left"]).into_iter().collect(),
                    own: map(&l["own"]).into_iter().collect(),
                    gone: map(&l["gone"])
                        .into_iter()
                        .map(|(i, g)| {
                            // (Each a plain time as kept before who and why were, or
                            // [`Gone`] as kept now.)
                            let g = map(&g)
                                .into_iter()
                                .filter_map(|(c, g)| Some((c, Gone::from_json(&g)?)))
                                .collect();
                            (i, g)
                        })
                        .collect(),
                    parked: map(&l["parked"]).into_iter().collect(),
                    out: l["out"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s.as_str().map(str::to_owned))
                        .collect(),
                    notes: l["notes"].as_array().cloned().unwrap_or_default(),
                    ev: strs(&l["ev"]).into_iter().collect(),
                    // (A state written before these were kept: none.)
                    del: map(&l["del"]).into_iter().collect(),
                    deleted: l["deleted"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|d| d.is_object())
                        .cloned()
                        .collect(),
                    refuse: l["refuse"] == true,
                    need: map(&l["need"])
                        .into_iter()
                        .filter_map(|(i, h)| Some((i, h.as_str()?.to_owned())))
                        .collect(),
                    answered: BTreeSet::new(),
                    turn: 0,
                    same: Default::default(),
                    // (A state written before this was kept: none yet.)
                    news: map(&l["news"])
                        .into_iter()
                        .filter_map(|(c, at)| Some((c, at.as_u64()?)))
                        .collect(),
                    seen: BTreeMap::new(),
                    seen_put: 0,
                    last_pass: None,
                    passes: 0,
                    sent_seq: None,
                };
                (t, link)
            })
            .collect();
        State {
            campus: v["campus"].as_str().unwrap_or("").to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            index_in_hours: v["index_in_hours"] == true,
            folder: v["folder"].as_str().unwrap_or("").to_owned(),
            on_demand: v["on_demand"] == true,
            pins: map(&v["pins"])
                .into_iter()
                .map(|(h, p)| {
                    let set = |k: &str| -> BTreeSet<String> {
                        p[k].as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|x| x.as_str().map(str::to_owned))
                            .collect()
                    };
                    (
                        h,
                        Pins {
                            ids: set("ids"),
                            sets: set("sets"),
                            // (A state written before kinds were pinned: none.)
                            kinds: map(&p["kinds"])
                                .into_iter()
                                .map(|(s, k)| (s, strs(&k).into_iter().collect::<BTreeSet<_>>()))
                                .filter(|(_, k)| !k.is_empty())
                                .collect(),
                        },
                    )
                })
                .collect(),
            wanted: v["wanted"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
            links,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;

    fn dir(t: &str) -> TempDir {
        TempDir::new(&format!("lib-sync-{t}"))
    }

    /// A campus: its library (files hashed), its sync through `place`.
    struct Campus {
        ix: Mutex<Index>,
        sync: SetSync,
    }

    impl Campus {
        fn new(lib: &Path, name: &str, place: &Path) -> Campus {
            let mut ix = Index::open(lib);
            ix.rescan();
            hash_all(&mut ix);
            let sync = SetSync::open(lib, name);
            sync.set_place(Some(Arc::new(FolderPlace::new(place))));
            Campus {
                ix: Mutex::new(ix),
                sync,
            }
        }

        /// Both kinds of step, as the library's threads run them.
        fn round(&self) {
            let ix = &self.ix;
            self.sync.step(ix, &|_| {}).unwrap();
            self.sync.files_step(ix, &|_| {}).unwrap();
            self.sync.step(ix, &|_| {}).unwrap();
        }

        fn look(&self) {
            let mut ix = self.ix.lock_ok();
            ix.rescan();
            hash_all(&mut ix);
        }

        /// One step of the index's changes alone: what changed here sent, then what came
        /// taken in.
        fn step(&self) {
            self.sync.step(&self.ix, &|_| {}).unwrap();
        }
    }

    fn hash_all(ix: &mut Index) {
        for (id, path) in ix.unhashed() {
            let f = ix.full(&path).unwrap();
            let m = std::fs::metadata(&f).unwrap();
            let sha = index::sha256_of(&f, 0).unwrap();
            ix.set_sha(&id, (m.len(), index::mtime_of(&m)), sha);
        }
    }

    fn make_set(ix: &mut Index, name: &str, items: &[&str]) -> String {
        let id = index::new_id();
        ix.sets.insert(
            id.clone(),
            Set {
                id: id.clone(),
                name: name.to_owned(),
                items: items.iter().map(|s| (*s).to_owned()).collect(),
                ..Default::default()
            },
        );
        ix.top_sets.push(id.clone());
        id
    }

    fn id_of(ix: &Index, path: &str) -> String {
        ix.by_path(path).unwrap().id.clone()
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                copy_dir(&e.path(), &to.join(e.file_name()));
            } else {
                std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
            }
        }
    }

    /// A library's folder copied (restored at another campus) while the first goes on:
    /// the copy notices its campus id in use, takes a new one, and each takes in the
    /// other's changes from then on.
    #[test]
    fn a_copied_library_takes_a_new_campus_id() {
        let (la, lc, place) = (dir("copy-a"), dir("copy-c"), dir("copy-place"));
        std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
        std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
        let a = Campus::new(&la, "North", &place);
        let (w, o, top) = {
            let mut ix = a.ix.lock_ok();
            let (w, o) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Outro.mp4"));
            let top = make_set(&mut ix, "Easter", &[&w, &o]);
            (w, o, top)
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
        a.round();
        a.ix.lock_ok().save().unwrap();
        a.sync.save_state();
        copy_dir(&la, &lc);
        let c = Campus::new(&lc, "North", &place);
        let first = a.sync.state.lock_ok().campus.clone();
        assert_eq!(c.sync.state.lock_ok().campus, first);

        a.ix.lock_ok().items.get_mut(&w).unwrap().title = "From A".into();
        a.round();
        c.ix.lock_ok().items.get_mut(&o).unwrap().title = "From C".into();
        c.round();
        assert_eq!(a.sync.state.lock_ok().campus, first);
        assert_ne!(c.sync.state.lock_ok().campus, first);
        assert_eq!(c.ix.lock_ok().get(&w).unwrap().title, "From A");
        a.round();
        assert_eq!(a.ix.lock_ok().get(&o).unwrap().title, "From C");
        assert_eq!(a.ix.lock_ok().get(&w).unwrap().title, "From A");
        assert_eq!(c.ix.lock_ok().get(&o).unwrap().title, "From C");
    }

    /// A folder place's transfer under way ends when the library closes (its flag set),
    /// leaving nothing half-copied in the place.
    #[test]
    fn a_folder_place_stops_at_closing() {
        let (place, local) = (dir("cancel-place"), dir("cancel-local"));
        let at: &Path = &place;
        std::fs::write(at.join("f"), vec![7u8; 3 << 20]).unwrap();
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let p = FolderPlace::new(at).cancelled_by(flag.clone());
        p.download("f", &local.join("f")).unwrap();
        assert_eq!(std::fs::metadata(local.join("f")).unwrap().len(), 3 << 20);
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        let e = p.download("f", &local.join("g")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        let e = p.upload(&local.join("f"), "up/f").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(std::fs::read_dir(at.join("up")).unwrap().next().is_none());
    }

    /// Changes from the place reach only what the synced set holds: an item or a set of
    /// the library outside it is not merged away, deleted or changed by them.
    #[test]
    fn changes_reach_only_the_synced_set() {
        let (la, place) = (dir("reach-a"), dir("reach-place"));
        std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
        std::fs::write(la.join("Other.mp4"), b"other").unwrap();
        let a = Campus::new(&la, "North", &place);
        let (w, other, top, private) = {
            let mut ix = a.ix.lock_ok();
            let (w, other) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Other.mp4"));
            let top = make_set(&mut ix, "Easter", &[&w]);
            let private = make_set(&mut ix, "Private", &[&other]);
            (w, other, top, private)
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
        a.round();
        let forged = json!([
            {"k": "alias", "id": other, "from": other, "to": w},
            {"k": "set", "id": private, "now": {"name": "Changed", "items": []}},
            {"k": "set_gone", "id": private},
        ]);
        let place: &Path = &place;
        FolderPlace::new(place)
            .put(&batch_path(&top, "e000000000000001", 0), &encode(&forged))
            .unwrap();
        a.round();
        // (Read and passed: not merely not looked at.)
        assert_eq!(
            a.sync.state.lock_ok().links[&top]
                .read
                .get("e000000000000001"),
            Some(&0)
        );
        let ix = a.ix.lock_ok();
        assert!(ix.get(&other).is_some());
        assert_eq!(ix.sets[&private].name, "Private");
        assert_eq!(ix.sets[&private].items, vec![other.clone()]);
    }

    /// A recording in a synced set never leaves its campus, whatever the size limit: no
    /// entry sent, none at the other campus, no bytes in the place, nothing to fetch; the
    /// set's other items travel as ever, and one said to be a recording is passed over.
    #[test]
    fn a_recording_never_leaves_its_campus() {
        let (la, lb, place) = (dir("rec-a"), dir("rec-b"), dir("rec-place"));
        std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
        crate::recording::fake(&la, "Sunday", 480);
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let (w, r, top) = {
            let mut ix = a.ix.lock_ok();
            ix.set_sync_max_mb(0).unwrap();
            let (w, r) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Recordings/Sunday"));
            assert_eq!(ix.get(&r).unwrap().kind, crate::recording::KIND);
            let top = make_set(&mut ix, "Easter", &[&w, &r]);
            (w, r, top)
        };
        b.ix.lock_ok().set_sync_max_mb(0).unwrap();
        for c in [&a, &b] {
            c.sync
                .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
                .unwrap();
        }
        for _ in 0..2 {
            a.round();
            b.round();
        }
        {
            let ix = b.ix.lock_ok();
            assert!(ix.get(&w).is_some_and(|e| !e.away));
            assert!(ix.get(&r).is_none() && !ix.trash.contains_key(&r));
            assert!(!ix.items.values().any(|e| e.kind == crate::recording::KIND));
        }
        // Asked for or pinned there: nothing to fetch.
        assert_eq!(b.sync.fetch(&b.ix.lock_ok(), std::slice::from_ref(&r)), 0);
        b.sync
            .pins(
                &b.ix.lock_ok(),
                "show",
                "add",
                std::slice::from_ref(&r),
                &[],
                &BTreeMap::new(),
            )
            .unwrap();
        b.round();
        assert!(b.ix.lock_ok().get(&r).is_none());
        // In the place: the other item's bytes alone, and no entry for it in any change.
        let shas: Vec<String> = std::fs::read_dir(place.join(&top).join("f"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            shas,
            [a.ix.lock_ok().get(&w).unwrap().sha256.clone().unwrap()]
        );
        let mut items = Vec::new();
        for c in std::fs::read_dir(place.join(&top).join("c"))
            .unwrap()
            .flatten()
        {
            for f in std::fs::read_dir(c.path()).unwrap().flatten() {
                let bytes = std::fs::read(f.path()).unwrap();
                for rec in decode(&bytes)
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default()
                {
                    if rec["k"] == "item" {
                        items.push(rec["id"].as_str().unwrap_or("").to_owned());
                    }
                }
            }
        }
        assert!(items.contains(&w) && !items.contains(&r), "{items:?}");
        // A recording a forged change says comes is not taken in.
        let forged = json!([{"k": "item", "id": "00000000000000ab", "was": null,
            "now": {"size": 4, "sha256": null, "title": "", "tags": [], "kind": "recording"},
            "name": "Forged", "folder": "Easter"}]);
        FolderPlace::new(&*place)
            .put(&batch_path(&top, "e000000000000001", 0), &encode(&forged))
            .unwrap();
        b.round();
        assert!(b.ix.lock_ok().get("00000000000000ab").is_none());
    }

    /// A file in the library's exports in a synced set never leaves its campus: no entry,
    /// no bytes, nothing to fetch or pin at the other; a change another campus says it
    /// made to it is passed over. A set named `Exports` comes in at the other campus
    /// beside the exports, its items travelling as ever.
    #[test]
    fn an_export_never_leaves_its_campus() {
        let (la, lb, place) = (dir("exp-a"), dir("exp-b"), dir("exp-place"));
        std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
        std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
        std::fs::create_dir_all(la.join("Exports/Sunday")).unwrap();
        std::fs::write(la.join("Exports/Sunday/main.wav"), b"the mix").unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let (w, x, o, top, named) = {
            let mut ix = a.ix.lock_ok();
            let w = id_of(&ix, "Welcome.mp4");
            let x = id_of(&ix, "Exports/Sunday/main.wav");
            let o = id_of(&ix, "Outro.mp4");
            assert!(ix.get(&x).unwrap().local_only());
            let top = make_set(&mut ix, "Easter", &[&w, &x]);
            let named = make_set(&mut ix, "Exports", &[&o]);
            (w, x, o, top, named)
        };
        for c in [&a, &b] {
            for s in [&top, &named] {
                c.sync
                    .link_with(&c.ix.lock_ok(), s, Some(Mode::Both), Some(false))
                    .unwrap();
            }
        }
        for _ in 0..2 {
            a.round();
            b.round();
        }
        {
            let ix = b.ix.lock_ok();
            assert!(ix.get(&w).is_some_and(|e| !e.away));
            assert!(ix.get(&x).is_none() && !ix.trash.contains_key(&x));
            // (Not in the exports there: it travels on.)
            let e = ix.get(&o).unwrap();
            assert!(
                e.path.starts_with("Exports (synced)/") && !e.local_only(),
                "{}",
                e.path
            );
        }
        assert_eq!(b.sync.fetch(&b.ix.lock_ok(), std::slice::from_ref(&x)), 0);
        b.sync
            .pins(
                &b.ix.lock_ok(),
                "show",
                "add",
                std::slice::from_ref(&x),
                &[],
                &BTreeMap::new(),
            )
            .unwrap();
        b.round();
        assert!(b.ix.lock_ok().get(&x).is_none());
        // In the place: the other item's bytes alone.
        let shas: Vec<String> = std::fs::read_dir(place.join(&top).join("f"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            shas,
            [a.ix.lock_ok().get(&w).unwrap().sha256.clone().unwrap()]
        );
        // A change to it said to come from another campus: passed over.
        let forged = json!([{"k": "item", "id": x, "was": null,
            "now": {"size": 4, "sha256": null, "title": "Forged", "tags": [], "kind": "sound"},
            "name": "main.wav", "folder": "Easter"}]);
        FolderPlace::new(&*place)
            .put(&batch_path(&top, "e000000000000001", 0), &encode(&forged))
            .unwrap();
        a.round();
        assert!(a.sync.choice(&x).is_none() && a.sync.item_state(&x).is_none());
        let ix = a.ix.lock_ok();
        let e = ix.get(&x).unwrap();
        assert!(e.title.is_empty() && e.path == "Exports/Sunday/main.wav");
    }

    /// A set sent from one campus arrives at another with its items' ids, entries first
    /// and then their bytes; changes and deletes follow it, and marks travel.
    #[test]
    fn a_synced_set_arrives_with_the_same_ids() {
        let (la, lb, place) = (dir("a"), dir("b"), dir("place"));
        std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
        std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let (w, o, top) = {
            let mut ix = a.ix.lock_ok();
            let (w, o) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Outro.mp4"));
            let top = make_set(&mut ix, "Easter", &[&w, &o]);
            (w, o, top)
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
        a.round();
        // The entries first: here, not yet with their files.
        b.sync.step(&b.ix, &|_| {}).unwrap();
        {
            let ix = b.ix.lock_ok();
            assert_eq!(ix.sets[&top].items, vec![w.clone(), o.clone()]);
            let e = ix.get(&w).unwrap();
            assert!(e.away);
            assert_eq!(e.path, "Easter/Welcome.mp4");
            assert_eq!(b.sync.item_state(&w).unwrap()["state"], "fetching");
        }
        b.sync.files_step(&b.ix, &|_| {}).unwrap();
        {
            let ix = b.ix.lock_ok();
            let e = ix.get(&w).unwrap();
            assert!(!e.away && b.sync.item_state(&w).is_none());
            assert_eq!(
                std::fs::read(lb.join("Easter/Welcome.mp4")).unwrap(),
                b"welcome"
            );
        }
        // A look at the folder takes the arrived files as they are.
        b.look();
        assert_eq!(id_of(&b.ix.lock_ok(), "Easter/Welcome.mp4"), w);
        b.round();
        a.round();
        assert_eq!(a.ix.lock_ok().items.len(), 2);

        // A title changed at one campus shows at the other.
        a.ix.lock_ok().items.get_mut(&w).unwrap().title = "Welcome!".into();
        a.round();
        b.round();
        assert_eq!(b.ix.lock_ok().get(&w).unwrap().title, "Welcome!");

        // Marks travel: a delete at the other campus is warned about them.
        b.ix.lock_ok()
            .mark("show", "add", std::slice::from_ref(&o))
            .unwrap();
        b.round();
        a.round();
        assert_eq!(a.ix.lock_ok().holders(&o), vec!["show@South".to_owned()]);
        b.ix.lock_ok()
            .mark("show", "remove", std::slice::from_ref(&o))
            .unwrap();
        b.round();
        a.round();
        assert!(a.ix.lock_ok().holders(&o).is_empty());

        // Deleted at one: in the trash at the other.
        a.ix.lock_ok().delete(&o, "x").unwrap();
        a.round();
        b.round();
        assert!(b.ix.lock_ok().get(&o).is_none());
        assert!(b.ix.lock_ok().trash().iter().any(|t| t.entry.id == o));
    }

    /// One campus publishes, the other takes: the taking campus's in-use marks still reach
    /// the publishing one, and a delete from there never trashes an item held here.
    #[test]
    fn held_items_stay_and_marks_travel_one_way_links() {
        let (la, lb, place) = (dir("held-a"), dir("held-b"), dir("held-place"));
        std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
        std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let (w, o, top) = {
            let mut ix = a.ix.lock_ok();
            let (w, o) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Outro.mp4"));
            let top = make_set(&mut ix, "Easter", &[&w, &o]);
            (w, o, top)
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
            .unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
            .unwrap();
        a.round();
        b.round();
        assert_eq!(b.ix.lock_ok().items.len(), 2);
        // Marks from the campus that only takes reach the one that publishes.
        b.ix.lock_ok()
            .mark("show", "add", std::slice::from_ref(&o))
            .unwrap();
        b.round();
        a.round();
        assert_eq!(a.ix.lock_ok().holders(&o), vec!["show@South".to_owned()]);
        // Deleted there before the mark here arrived: kept here while held.
        b.ix.lock_ok()
            .mark("show", "add", std::slice::from_ref(&w))
            .unwrap();
        a.ix.lock_ok().delete(&w, "x").unwrap();
        a.round();
        b.round();
        assert!(b.ix.lock_ok().get(&w).is_some(), "a held item was trashed");

        // In a set of this campus's own, or with a file of its own attached: kept too.
        b.ix.lock_ok()
            .mark("show", "remove", std::slice::from_ref(&o))
            .unwrap();
        b.round();
        a.round();
        let mine = make_set(&mut b.ix.lock_ok(), "Ours", &[&o]);
        a.ix.lock_ok().delete(&o, "x").unwrap();
        a.round();
        b.round();
        assert!(
            b.ix.lock_ok().get(&o).is_some(),
            "an item in a set here was trashed"
        );
        assert_eq!(b.ix.lock_ok().sets[&mine].items, vec![o.clone()]);
        std::fs::write(la.join("Third.mp4"), b"third").unwrap();
        a.look();
        let t = id_of(&a.ix.lock_ok(), "Third.mp4");
        a.ix.lock_ok()
            .sets
            .get_mut(&top)
            .unwrap()
            .items
            .push(t.clone());
        a.round();
        b.round();
        std::fs::write(lb.join("Third.srt"), b"subtitles").unwrap();
        b.look();
        {
            let mut ix = b.ix.lock_ok();
            let sub = id_of(&ix, "Third.srt");
            ix.items.get_mut(&sub).unwrap().attached_to = Some(t.clone());
        }
        a.ix.lock_ok().delete(&t, "x").unwrap();
        a.round();
        b.round();
        assert!(
            b.ix.lock_ok().get(&t).is_some(),
            "an item with a file attached here was trashed"
        );
    }

    /// Both campuses change one item before either sees the other's: nothing picked, a
    /// choice at each; made at one, both agree.
    #[test]
    fn both_changed_is_a_choice() {
        let (la, lb, place) = (dir("both-a"), dir("both-b"), dir("both-place"));
        std::fs::write(la.join("Song.mp3"), b"song").unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let (s, top) = {
            let mut ix = a.ix.lock_ok();
            let s = id_of(&ix, "Song.mp3");
            (s.clone(), make_set(&mut ix, "Songs", &[&s]))
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
        a.round();
        b.round();
        a.ix.lock_ok().items.get_mut(&s).unwrap().title = "North's".into();
        b.ix.lock_ok().items.get_mut(&s).unwrap().title = "South's".into();
        a.round();
        b.round();
        a.round();
        assert_eq!(a.sync.item_state(&s).unwrap()["state"], "needs_choice");
        assert_eq!(b.sync.item_state(&s).unwrap()["state"], "needs_choice");
        assert_eq!(a.ix.lock_ok().get(&s).unwrap().title, "North's");
        assert_eq!(b.ix.lock_ok().get(&s).unwrap().title, "South's");
        assert_eq!(a.sync.choice(&s).unwrap()["now"]["title"], "South's");

        a.sync.choose(&mut a.ix.lock_ok(), &s, true).unwrap();
        assert_eq!(a.ix.lock_ok().get(&s).unwrap().title, "South's");
        a.round();
        b.round();
        a.round();
        assert!(a.sync.item_state(&s).is_none() && b.sync.item_state(&s).is_none());
        assert_eq!(b.ix.lock_ok().get(&s).unwrap().title, "South's");
    }

    /// New bytes for an item at one campus replace the file at the other (put in place
    /// whole); sets changed on both sides are merged.
    #[test]
    fn new_bytes_and_sets_changed_on_both_sides() {
        let (la, lb, place) = (dir("bytes-a"), dir("bytes-b"), dir("bytes-place"));
        std::fs::write(la.join("Loop.mp4"), b"loop one").unwrap();
        std::fs::write(la.join("Extra.mp4"), b"extra").unwrap();
        std::fs::write(lb.join("Local.mp4"), b"local").unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let (l, x, top) = {
            let mut ix = a.ix.lock_ok();
            let l = id_of(&ix, "Loop.mp4");
            let x = id_of(&ix, "Extra.mp4");
            (l.clone(), x, make_set(&mut ix, "Loops", &[&l]))
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
        a.round();
        b.round();
        b.look();

        std::fs::write(la.join("Loop.mp4"), b"loop two, longer").unwrap();
        a.look();
        a.round();
        b.round();
        assert_eq!(
            std::fs::read(lb.join("Loops/Loop.mp4")).unwrap(),
            b"loop two, longer"
        );
        b.look();
        assert!(b.sync.item_state(&l).is_none());

        // Items added on both sides at once: both kept.
        let mine = id_of(&b.ix.lock_ok(), "Local.mp4");
        a.ix.lock_ok()
            .sets
            .get_mut(&top)
            .unwrap()
            .items
            .push(x.clone());
        b.ix.lock_ok()
            .sets
            .get_mut(&top)
            .unwrap()
            .items
            .push(mine.clone());
        a.round();
        b.round();
        a.round();
        b.round();
        // (In the same order at both: the order is the campus with the lower id's.)
        let got = a.ix.lock_ok().sets[&top].items.clone();
        assert_eq!(b.ix.lock_ok().sets[&top].items, got);
        let mut sorted = got.clone();
        sorted.sort();
        let mut want = vec![l.clone(), x.clone(), mine.clone()];
        want.sort();
        assert_eq!(sorted, want);
        assert_eq!(got[0], l);
        assert!(a.ix.lock_ok().get(&mine).is_some());
    }

    /// On-demand: items come as entries only; a pinned set's and one asked for are
    /// fetched.
    #[test]
    fn on_demand_fetches_only_what_is_pinned_or_asked_for() {
        let (la, lb, place) = (dir("od-a"), dir("od-b"), dir("od-place"));
        for n in ["One", "Two", "Three"] {
            std::fs::write(la.join(format!("{n}.mp4")), n.as_bytes()).unwrap();
        }
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let (one, two, three, top, sub) = {
            let mut ix = a.ix.lock_ok();
            let (one, two, three) = (
                id_of(&ix, "One.mp4"),
                id_of(&ix, "Two.mp4"),
                id_of(&ix, "Three.mp4"),
            );
            let top = make_set(&mut ix, "All", &[&one]);
            let sub = make_set(&mut ix, "Sub", &[&two]);
            ix.top_sets.retain(|t| *t != sub);
            ix.sets.get_mut(&sub).unwrap().parent = Some(top.clone());
            ix.sets.get_mut(&top).unwrap().children.push(sub.clone());
            ix.sets.get_mut(&top).unwrap().items.push(three.clone());
            (one, two, three, top, sub)
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
            .unwrap();
        b.sync.set_options(None, None, None, Some(true)).unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
            .unwrap();
        a.round();
        b.round();
        {
            let ix = b.ix.lock_ok();
            assert!([&one, &two, &three].iter().all(|i| ix.get(i).unwrap().away));
            assert_eq!(b.sync.space(&ix)["not_local"], 3);
        }
        let ix = b.ix.lock_ok();
        assert_eq!(
            b.sync
                .pins(
                    &ix,
                    "show",
                    "set",
                    &[],
                    std::slice::from_ref(&sub),
                    &BTreeMap::new()
                )
                .unwrap(),
            1
        );
        assert!(
            b.sync
                .pins(&ix, "show", "nope", &[], &[], &BTreeMap::new())
                .is_err()
        );
        assert_eq!(b.sync.fetch(&ix, std::slice::from_ref(&three)), 1);
        drop(ix);
        b.round();
        let ix = b.ix.lock_ok();
        assert!(ix.get(&one).unwrap().away);
        assert!(!ix.get(&two).unwrap().away && !ix.get(&three).unwrap().away);
        assert_eq!(b.sync.space(&ix)["not_local"], 1);
        assert_eq!(b.sync.space(&ix)["pinned"], 1);
    }

    /// On-demand, kinds of entry pinned in a set: the files of its entries of those kinds
    /// come (in the sets under it too), not its media items nor its other entries; the
    /// pins read back, are taken away again, and a kind that isn't one is refused.
    #[test]
    fn pins_by_entry_kind_keep_only_those_entries_files() {
        let (la, lb, place) = (dir("kinds-a"), dir("kinds-b"), dir("kinds-place"));
        for n in ["Media", "Song", "Slide", "Media2", "Song2"] {
            std::fs::write(la.join(format!("{n}.mp4")), n.as_bytes()).unwrap();
        }
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let entry = |id: &str, kind: &str, item: &str| index::SetEntry {
            id: id.into(),
            kind: kind.into(),
            name: id.into(),
            item: Some(item.to_owned()),
            rev: 1,
            ..Default::default()
        };
        let (ids, top) = {
            let mut ix = a.ix.lock_ok();
            let ids: Vec<String> = ["Media", "Song", "Slide", "Media2", "Song2"]
                .iter()
                .map(|n| id_of(&ix, &format!("{n}.mp4")))
                .collect();
            let top = make_set(&mut ix, "Sunday", &[&ids[0]]);
            let sub = make_set(&mut ix, "Evening", &[&ids[3]]);
            ix.top_sets.retain(|t| *t != sub);
            ix.sets.get_mut(&sub).unwrap().parent = Some(top.clone());
            let s = ix.sets.get_mut(&top).unwrap();
            s.children.push(sub.clone());
            s.entries.insert(
                "00000000000000c1".into(),
                entry("00000000000000c1", "song", &ids[1]),
            );
            s.entries.insert(
                "00000000000000c2".into(),
                entry("00000000000000c2", "slide", &ids[2]),
            );
            s.settle();
            let s = ix.sets.get_mut(&sub).unwrap();
            s.entries.insert(
                "00000000000000c3".into(),
                entry("00000000000000c3", "song", &ids[4]),
            );
            s.settle();
            (ids, top)
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
            .unwrap();
        b.sync.set_options(None, None, None, Some(true)).unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
            .unwrap();
        a.round();
        b.round();
        assert!(ids.iter().all(|i| b.ix.lock_ok().get(i).unwrap().away));
        let kinds = |k: &[&str]| -> BTreeMap<String, Vec<String>> {
            BTreeMap::from([(top.clone(), k.iter().map(|x| (*x).to_owned()).collect())])
        };
        {
            let ix = b.ix.lock_ok();
            assert!(
                b.sync
                    .pins(&ix, "show", "set", &[], &[], &kinds(&["Not A Kind"]))
                    .is_err()
            );
            assert_eq!(
                b.sync
                    .pins(&ix, "show", "set", &[], &[], &kinds(&["song"]))
                    .unwrap(),
                1
            );
            // (The same kind again: still one pin.)
            assert_eq!(
                b.sync
                    .pins(&ix, "show", "add", &[], &[], &kinds(&["song"]))
                    .unwrap(),
                1
            );
        }
        b.round();
        {
            let ix = b.ix.lock_ok();
            let here = |i: usize| !ix.get(&ids[i]).unwrap().away;
            assert!(here(1) && here(4), "the songs' files came");
            assert!(
                !here(0) && !here(2) && !here(3),
                "only the songs' files come"
            );
            assert_eq!(b.sync.space(&ix)["pinned"], 2);
        }
        let p = b.sync.pinned("show");
        assert_eq!(p["count"], 1);
        assert_eq!(p["kinds"][&top], json!(["song"]));
        assert_eq!(p["ids"], json!([]));
        assert_eq!(b.sync.pinned("nobody")["count"], 0);
        // Kept through a restart of the sync.
        let back = SetSync::open(&lb, "South");
        assert_eq!(back.pinned("show"), p);
        // Taken away: all of the set's kinds when none is named.
        let ix = b.ix.lock_ok();
        assert_eq!(
            b.sync
                .pins(&ix, "show", "remove", &[], &[], &kinds(&[]))
                .unwrap(),
            0
        );
        assert_eq!(b.sync.pinned("show")["kinds"], json!({}));
    }

    /// A sync state written before kinds of entry could be pinned loads, its pins as they
    /// were; one with kinds keeps them through a write and a read.
    #[test]
    fn an_older_sync_state_loads() {
        let d = dir("old-state");
        std::fs::create_dir_all(d.join(META_DIR)).unwrap();
        let old = json!({"campus": "00000000000000aa", "name": "North", "on_demand": true,
            "pins": {"show": {"ids": ["00000000000000a1"], "sets": ["00000000000000b1"]}},
            "wanted": [], "links": {}});
        std::fs::write(d.join(META_DIR).join(STATE_FILE), old.to_string()).unwrap();
        let s = SetSync::open(&d, "North");
        assert_eq!(
            s.pinned("show"),
            json!({"count": 2, "ids": ["00000000000000a1"], "sets": ["00000000000000b1"],
                "kinds": {}})
        );
        assert_eq!(s.status()["campus"], "00000000000000aa");
        let mut st = State::from_json(&old);
        st.pins.get_mut("show").unwrap().kinds.insert(
            "00000000000000b1".into(),
            BTreeSet::from(["song".to_owned(), "slide".to_owned()]),
        );
        assert_eq!(State::from_json(&st.to_json()).pins, st.pins);
    }

    /// Per set, `passes` counts the passes finished and `to_send`/`pending` say whether a
    /// change made here waits for one: none before the first pass, a change here until
    /// the pass that sends it.
    #[test]
    fn pending_and_passes_move() {
        let (_la, _lb, _p, a, b, [w, _o, top]) = pair("pending", [true, true]);
        let at = |c: &Campus| {
            let seq = c.ix.lock_ok().seq();
            c.sync.status_at(seq)["sets"][0].clone()
        };
        let before = at(&a);
        assert_eq!(before["to_send"], false, "{before}");
        assert_eq!(before["pending"], 0);
        let passes = before["passes"].as_u64().unwrap();
        assert!(passes > 0);
        a.ix.lock_ok().set_info(&w, "Changed", &[]).unwrap();
        let now = at(&a);
        assert_eq!(now["to_send"], true, "{now}");
        assert!(now["pending"].as_u64().unwrap() >= 1);
        a.step();
        let after = at(&a);
        assert_eq!(after["to_send"], false, "{after}");
        assert_eq!(after["passes"].as_u64().unwrap(), passes + 1);
        // (What came in at the other campus: one more pass there, then nothing to send.)
        b.step();
        assert_eq!(b.ix.lock_ok().get(&w).unwrap().title, "Changed");
        b.step();
        assert_eq!(at(&b)["to_send"], false);
        // The link changed: pending until its next pass.
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), None)
            .unwrap();
        assert_eq!(at(&a)["to_send"], true);
        a.step();
        assert_eq!(at(&a)["to_send"], false);
    }

    /// Two campuses move the same set at once, each under another set: after the merge
    /// it is under one parent at both, listed by that parent only.
    #[test]
    fn a_set_moved_at_two_campuses_ends_under_one_parent() {
        let (_la, _lb, _p, a, b, [_w, _o, top]) = pair("two-parents", [true, true]);
        let (p2, p3, x) = {
            let mut ix = a.ix.lock_ok();
            let mut under = |name: &str| {
                let id = make_set(&mut ix, name, &[]);
                ix.top_sets.retain(|t| *t != id);
                ix.sets.get_mut(&id).unwrap().parent = Some(top.clone());
                ix.sets.get_mut(&top).unwrap().children.push(id.clone());
                id
            };
            (under("Two"), under("Three"), under("Moved"))
        };
        both(&a, &b);
        assert_eq!(
            b.ix.lock_ok().sets[&x].parent.as_deref(),
            Some(top.as_str())
        );
        let move_to = |c: &Campus, to: &str| {
            let mut ix = c.ix.lock_ok();
            ix.sets.get_mut(&top).unwrap().children.retain(|s| *s != x);
            ix.sets.get_mut(to).unwrap().children.push(x.clone());
            ix.sets.get_mut(&x).unwrap().parent = Some(to.to_owned());
        };
        move_to(&a, &p2);
        move_to(&b, &p3);
        both(&a, &b);
        let mut parents = Vec::new();
        for c in [&a, &b] {
            let ix = c.ix.lock_ok();
            let at = ix.sets[&x].parent.clone().unwrap();
            assert!(at == p2 || at == p3, "{at}");
            let listing: Vec<&String> = ix
                .sets
                .values()
                .filter(|s| s.children.contains(&x))
                .map(|s| &s.id)
                .collect();
            assert_eq!(listing, vec![&at], "listed under its parent only");
            assert!(!ix.top_sets.contains(&x));
            parents.push(at);
        }
        assert_eq!(parents[0], parents[1], "the same parent at both");
        // Settled: nothing more to send at either.
        both(&a, &b);
        for c in [&a, &b] {
            let seq = c.ix.lock_ok().seq();
            assert_eq!(c.sync.status_at(seq)["sets"][0]["to_send"], false);
        }
    }

    /// Moves the sync refuses: a synced top-level set under another set, a set of a
    /// synced tree out of it. A move inside the tree, and one into it from outside, are
    /// allowed and travel.
    #[test]
    fn moves_of_synced_sets() {
        let (_la, _lb, _p, a, b, [_w, _o, top]) = pair("moves", [true, true]);
        let (p2, p3, x, other) = {
            let mut ix = a.ix.lock_ok();
            let mut under = |name: &str| {
                let id = make_set(&mut ix, name, &[]);
                ix.top_sets.retain(|t| *t != id);
                ix.sets.get_mut(&id).unwrap().parent = Some(top.clone());
                ix.sets.get_mut(&top).unwrap().children.push(id.clone());
                id
            };
            let (p2, p3, x) = (under("Two"), under("Three"), under("Moved"));
            (p2, p3, x, make_set(&mut ix, "Elsewhere", &[]))
        };
        both(&a, &b);
        {
            let ix = a.ix.lock_ok();
            let e = a
                .sync
                .may_move(&ix, &top, Some(other.as_str()))
                .unwrap_err();
            assert!(
                e.contains("synced with other campuses as a top-level set"),
                "{e}"
            );
            assert!(e.contains("stop its sync first"), "{e}");
            let e = a.sync.may_move(&ix, &x, None).unwrap_err();
            assert!(
                e.contains("\"Moved\" is part of the synced set \"Easter\""),
                "{e}"
            );
            assert!(a.sync.may_move(&ix, &x, Some(other.as_str())).is_err());
            assert!(a.sync.may_move(&ix, &top, None).is_ok(), "where it is");
            assert!(a.sync.may_move(&ix, &x, Some(p3.as_str())).is_ok());
            assert!(a.sync.may_move(&ix, &other, Some(p2.as_str())).is_ok());
            assert!(a.sync.may_move(&ix, &p2, Some(top.as_str())).is_ok());
        }
        // Inside the tree, and into it from outside: both travel.
        {
            let mut ix = a.ix.lock_ok();
            ix.sets.get_mut(&top).unwrap().children.retain(|s| *s != x);
            ix.sets.get_mut(&p3).unwrap().children.push(x.clone());
            ix.sets.get_mut(&x).unwrap().parent = Some(p3.clone());
            ix.top_sets.retain(|t| *t != other);
            ix.sets.get_mut(&p2).unwrap().children.push(other.clone());
            ix.sets.get_mut(&other).unwrap().parent = Some(p2.clone());
        }
        both(&a, &b);
        let ix = b.ix.lock_ok();
        assert_eq!(ix.sets[&x].parent.as_deref(), Some(p3.as_str()));
        assert_eq!(ix.sets[&p3].children, vec![x.clone()]);
        assert!(!ix.sets[&top].children.contains(&x));
        assert_eq!(ix.sets[&other].name, "Elsewhere");
        assert_eq!(ix.sets[&other].parent.as_deref(), Some(p2.as_str()));
        assert_eq!(ix.sets[&p2].children, vec![other.clone()]);
        assert!(!ix.top_sets.contains(&other));
    }

    /// On-demand, room is made from unpinned files not used lately, least recently used
    /// first; never a pinned or held one.
    #[test]
    fn unpinned_files_are_let_go_of_for_room() {
        let (la, lb, place) = (dir("go-a"), dir("go-b"), dir("go-place"));
        for n in ["Old", "Older", "Pinned", "Held"] {
            std::fs::write(la.join(format!("{n}.mp4")), n.as_bytes()).unwrap();
        }
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let top = {
            let mut ix = a.ix.lock_ok();
            let ids: Vec<String> = ["Old", "Older", "Pinned", "Held"]
                .iter()
                .map(|n| id_of(&ix, &format!("{n}.mp4")))
                .collect();
            let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            make_set(&mut ix, "All", &refs)
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
            .unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
            .unwrap();
        a.round();
        b.round();
        b.sync.set_options(None, None, None, Some(true)).unwrap();
        let mut ix = b.ix.lock_ok();
        let id = |n: &str| id_of(&ix, &format!("All/{n}.mp4"));
        let (old, older, pinned, held) = (id("Old"), id("Older"), id("Pinned"), id("Held"));
        b.sync
            .pins(
                &ix,
                "show",
                "set",
                std::slice::from_ref(&pinned),
                &[],
                &BTreeMap::new(),
            )
            .unwrap();
        ix.mark("player", "add", std::slice::from_ref(&held))
            .unwrap();
        let long_ago = idn_common::epoch::secs() - 90 * 86_400;
        for (i, at) in [
            (&old, long_ago + 10),
            (&older, long_ago),
            (&pinned, 0),
            (&held, 0),
        ] {
            let e = ix.items.get_mut(i).unwrap();
            (e.used, e.added) = (at, at);
        }
        // Room for one: the least recently used goes.
        let gone = std::cell::Cell::new(0);
        let st = b.sync.state.lock_ok().clone();
        let enough = || gone.get() >= 1;
        let n = let_go(&mut ix, &st, &|| {
            let e = enough();
            gone.set(gone.get() + 1);
            e
        });
        assert_eq!(n, 1);
        assert!(ix.get(&older).unwrap().away && !lb.join("All/Older.mp4").exists());
        assert!(!ix.get(&old).unwrap().away);
        // As much as it takes: never the pinned or the held one.
        assert_eq!(let_go(&mut ix, &st, &|| false), 1);
        assert!(ix.get(&old).unwrap().away);
        assert!(!ix.get(&pinned).unwrap().away && !ix.get(&held).unwrap().away);
    }

    /// On-demand, files let go of when asked: used lately or not, never a pinned or held
    /// one, nor one the place hasn't got (each counted as kept); a set asked for must be
    /// synced; a library keeping a full copy refuses. One let go of comes back when asked
    /// for.
    #[test]
    fn files_are_let_go_of_on_request() {
        let (la, lb, place) = (dir("ask-a"), dir("ask-b"), dir("ask-place"));
        for n in ["Fresh", "Pinned", "Held"] {
            std::fs::write(la.join(format!("{n}.mp4")), n.as_bytes()).unwrap();
        }
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let top = {
            let mut ix = a.ix.lock_ok();
            let ids: Vec<String> = ["Fresh", "Pinned", "Held"]
                .iter()
                .map(|n| id_of(&ix, &format!("{n}.mp4")))
                .collect();
            let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            make_set(&mut ix, "All", &refs)
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
            .unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
            .unwrap();
        a.round();
        b.round();
        // Not on demand: a full copy, nothing let go of.
        let e = b
            .sync
            .let_go_here(&mut b.ix.lock_ok(), &[], None)
            .unwrap_err();
        assert_eq!(e, "the library keeps a full copy");
        b.sync.set_options(None, None, None, Some(true)).unwrap();
        // One more here, in the set but never in the place.
        std::fs::write(lb.join("All/Local.mp4"), b"local").unwrap();
        b.look();
        let mut ix = b.ix.lock_ok();
        let id = |n: &str| id_of(&ix, &format!("All/{n}.mp4"));
        let (fresh, pinned, held, local) = (id("Fresh"), id("Pinned"), id("Held"), id("Local"));
        ix.sets.get_mut(&top).unwrap().items.push(local.clone());
        b.sync
            .pins(
                &ix,
                "show",
                "set",
                std::slice::from_ref(&pinned),
                &[],
                &BTreeMap::new(),
            )
            .unwrap();
        ix.mark("player", "add", std::slice::from_ref(&held))
            .unwrap();
        // Used just now: let go of all the same.
        let now = idn_common::epoch::secs();
        for i in [&fresh, &pinned, &held, &local] {
            let e = ix.items.get_mut(i).unwrap();
            (e.used, e.added) = (now, now);
        }
        assert!(b.sync.let_go_here(&mut ix, &[], Some("nope")).is_err());
        let r = b.sync.let_go_here(&mut ix, &[], Some(&top)).unwrap();
        assert_eq!(
            r,
            json!({"files": 1, "bytes": "Fresh".len(), "kept": 3}),
            "{r}"
        );
        assert!(ix.get(&fresh).unwrap().away && !lb.join("All/Fresh.mp4").exists());
        for i in [&pinned, &held, &local] {
            assert!(!ix.get(i).unwrap().away, "{i}");
        }
        // Asked again: nothing more to let go of.
        let r = b
            .sync
            .let_go_here(&mut ix, std::slice::from_ref(&fresh), None)
            .unwrap();
        assert_eq!(r, json!({"files": 0, "bytes": 0, "kept": 0}));
        // Asked for: it comes back.
        assert_eq!(b.sync.fetch(&ix, std::slice::from_ref(&fresh)), 1);
        drop(ix);
        b.round();
        assert!(!b.ix.lock_ok().get(&fresh).unwrap().away);
        assert_eq!(std::fs::read(lb.join("All/Fresh.mp4")).unwrap(), b"Fresh");
    }

    /// Each synced set says when this campus last finished a pass of it, and each other
    /// campus when it was last at the place (its own clock) and when something new of it
    /// was last read here. Only that last is kept through a restart; a pass with nothing
    /// new writes nothing to the state.
    #[test]
    fn last_pass_seen_and_news_are_said() {
        let (la, lb, place) = (dir("times-a"), dir("times-b"), dir("times-place"));
        std::fs::write(la.join("A.mp4"), b"a").unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let top = {
            let mut ix = a.ix.lock_ok();
            let i = id_of(&ix, "A.mp4");
            make_set(&mut ix, "Shared", &[&i])
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
        assert!(a.sync.status()["sets"][0]["last_pass"].is_null());
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
            .unwrap();
        let start = now_ms();
        both(&a, &b);
        let near_now = |v: &Value| v.as_u64().is_some_and(|t| t >= start && t <= now_ms());
        for (c, other) in [(&a, "South"), (&b, "North")] {
            let st = c.sync.status();
            let set = &st["sets"][0];
            assert!(near_now(&set["last_pass"]), "{set}");
            let far = &set["campuses"][0];
            assert_eq!(far["name"], other);
            assert!(near_now(&far["last_news"]), "{far}");
            assert!(near_now(&far["last_seen"]), "{far}");
        }
        assert!(place.join(&top).join("c").read_dir().unwrap().all(|c| {
            let c = c.unwrap().path();
            std::fs::read_to_string(c.join("seen"))
                .unwrap()
                .parse::<u64>()
                .is_ok()
        }));
        // Nothing new: the state file stays as it was.
        let file = lb.join(META_DIR).join(STATE_FILE);
        let before = std::fs::read(&file).unwrap();
        b.sync.step(&b.ix, &|_| {}).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), before);
        // Started again: when news last came is kept, the rest said again once known.
        let news = b.sync.status()["sets"][0]["campuses"][0]["last_news"].clone();
        drop(b);
        let again = SetSync::open(&lb, "South");
        let st = again.status();
        let set = &st["sets"][0];
        assert!(set["last_pass"].is_null(), "{set}");
        assert_eq!(set["campuses"][0]["last_news"], news);
        assert!(set["campuses"][0]["last_seen"].is_null(), "{set}");
        // A state kept before these were: loads, nothing known yet.
        let mut links = Map::new();
        links.insert(
            top.clone(),
            json!({"mode": "both", "next": 3, "far": {"c2": {"name": "West"}}}),
        );
        let old = json!({"campus": "c1", "name": "East", "links": links});
        let st = State::from_json(&old);
        let l = &st.links[&top];
        assert!(l.news.is_empty() && l.seen.is_empty() && l.last_pass.is_none());
        assert_eq!((l.next, l.far["c2"]["name"].as_str()), (3, Some("West")));
    }

    /// A file over the size limit travels as an entry only: not copied to the place nor to
    /// the other campus on its own; asked for there, the campus that has it sends it. A
    /// campus without a limit asks for every file it waits for.
    #[test]
    fn files_over_the_size_limit_travel_as_entries() {
        let (la, lb, place) = (dir("big-a"), dir("big-b"), dir("big-place"));
        std::fs::write(la.join("Small.mp4"), b"small").unwrap();
        std::fs::write(la.join("Big.mp4"), vec![1u8; 3 << 19]).unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        for c in [&a, &b] {
            c.ix.lock_ok().set_sync_max_mb(1).unwrap();
        }
        let (small, big, top) = {
            let mut ix = a.ix.lock_ok();
            let (small, big) = (id_of(&ix, "Small.mp4"), id_of(&ix, "Big.mp4"));
            let top = make_set(&mut ix, "Shared", &[&small, &big]);
            (small, big, top)
        };
        let sha = a.ix.lock_ok().get(&big).unwrap().sha256.clone().unwrap();
        let in_place = |sha: &str| place.join(&top).join("f").join(sha).is_file();
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
            .unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
            .unwrap();
        for _ in 0..2 {
            a.round();
            b.round();
        }
        {
            let ix = b.ix.lock_ok();
            assert!(!ix.get(&small).unwrap().away);
            let e = ix.get(&big).unwrap();
            assert!(e.away && ix.too_big_to_sync(e.size));
            assert_eq!(e.size, 3 << 19);
            assert!(b.sync.item_state(&big).is_none(), "fetched on its own");
            assert_eq!(b.sync.space(&ix)["not_local"], 1);
        }
        assert!(!in_place(&sha) && !lb.join("Shared/Big.mp4").exists());

        // Asked for: the campus that has it sends it, then it comes.
        assert_eq!(b.sync.fetch(&b.ix.lock_ok(), std::slice::from_ref(&big)), 1);
        b.round();
        assert!(!in_place(&sha));
        a.round();
        assert!(in_place(&sha));
        b.round();
        assert!(!b.ix.lock_ok().get(&big).unwrap().away);
        assert_eq!(
            std::fs::read(lb.join("Shared/Big.mp4")).unwrap().len(),
            3 << 19
        );
        assert!(b.sync.state.lock_ok().links[&top].missing.is_empty());

        // No limit at the campus that takes: it waits for the file, asks, and it comes.
        b.ix.lock_ok().set_sync_max_mb(0).unwrap();
        std::fs::write(la.join("Later.mp4"), vec![2u8; 3 << 19]).unwrap();
        a.look();
        let later = id_of(&a.ix.lock_ok(), "Later.mp4");
        a.ix.lock_ok()
            .sets
            .get_mut(&top)
            .unwrap()
            .items
            .push(later.clone());
        a.round();
        b.round();
        assert_eq!(b.sync.item_state(&later).unwrap()["state"], "fetching");
        a.round();
        b.round();
        assert!(!b.ix.lock_ok().get(&later).unwrap().away);
    }

    /// The limit is the taking campus's own: raised, the next pass copies what it now
    /// allows; lowered, copies already made stay; 0 is none.
    #[test]
    fn the_size_limit_raised_lowered_and_none() {
        let (la, lb, place) = (dir("lim-a"), dir("lim-b"), dir("lim-place"));
        std::fs::write(la.join("Mid.mp4"), vec![1u8; 3 << 19]).unwrap();
        std::fs::write(la.join("Large.mp4"), vec![2u8; 3 << 20]).unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        b.ix.lock_ok().set_sync_max_mb(1).unwrap();
        let (mid, large, top) = {
            let mut ix = a.ix.lock_ok();
            let (mid, large) = (id_of(&ix, "Mid.mp4"), id_of(&ix, "Large.mp4"));
            let top = make_set(&mut ix, "Shared", &[&mid, &large]);
            (mid, large, top)
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
            .unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
            .unwrap();
        a.round();
        b.round();
        let away = |id: &str| b.ix.lock_ok().get(id).unwrap().away;
        assert!(away(&mid) && away(&large));

        b.ix.lock_ok().set_sync_max_mb(2).unwrap();
        b.round();
        assert!(!away(&mid) && away(&large));

        b.ix.lock_ok().set_sync_max_mb(1).unwrap();
        b.round();
        assert!(!away(&mid) && lb.join("Shared/Mid.mp4").is_file());
        assert!(b.sync.item_state(&mid).is_none());

        b.ix.lock_ok().set_sync_max_mb(0).unwrap();
        b.round();
        assert!(!away(&mid) && !away(&large));
    }

    /// The state lasts through a restart; a set only taken that isn't here yet comes.
    #[test]
    fn state_is_kept_and_a_taken_set_comes() {
        let (la, lb, place) = (dir("keep-a"), dir("keep-b"), dir("keep-place"));
        std::fs::write(la.join("A.mp4"), b"a").unwrap();
        let a = Campus::new(&la, "North", &place);
        let top = {
            let mut ix = a.ix.lock_ok();
            let i = id_of(&ix, "A.mp4");
            make_set(&mut ix, "Shared", &[&i])
        };
        a.sync
            .link_with(&a.ix.lock_ok(), &top, Some(Mode::Publish), Some(false))
            .unwrap();
        a.round();
        let b = Campus::new(&lb, "South", &place);
        let a_campus = a.sync.status()["campus"].clone();
        let p = b.sync.in_place().unwrap();
        assert_eq!(p[0]["name"], "Shared");
        // The campuses by name, read from the place for a set not synced here.
        assert_eq!(
            p[0]["campuses"],
            json!([{"id": a_campus.clone(), "name": "North"}])
        );
        assert!(
            b.sync
                .link(&b.ix.lock_ok(), "nope", Some(Mode::Take))
                .is_err()
        );
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Take), Some(false))
            .unwrap();
        b.round();
        assert_eq!(b.ix.lock_ok().top_sets, vec![top.clone()]);
        let campus = b.sync.status()["campus"].clone();
        // Synced here: the other campus as this one knows it, and this one here.
        let p = b.sync.in_place().unwrap();
        let campuses = p[0]["campuses"].as_array().unwrap();
        assert_eq!(campuses.len(), 2, "{campuses:?}");
        assert!(campuses.contains(&json!({"id": a_campus, "name": "North"})));
        assert!(campuses.contains(&json!({"id": campus.clone(), "name": "South", "here": true})));
        drop(b);
        let again = SetSync::open(&lb, "x");
        let st = again.status();
        assert_eq!(st["campus"], campus);
        assert_eq!(st["name"], "South");
        assert_eq!(st["sets"][0]["mode"], "take");
        assert_eq!(st["sets"][0]["campuses"][0]["name"], "North");
    }

    const E1: &str = "00000000000000e1";
    const E2: &str = "00000000000000e2";
    const E3: &str = "00000000000000e3";
    const F1: &str = "00000000000000f1";
    const F2: &str = "00000000000000f2";
    const M1: &str = "0000000000000a01";

    fn entry(id: &str, name: &str) -> Value {
        json!({"id": id, "kind": "playlist", "name": name})
    }

    /// A set as sync carries it: entries, folders and a layout.
    fn rich(entries: &[Value], folders: &[(&str, &str)], layout: Value, at: u64) -> Value {
        let e: Map<String, Value> = entries
            .iter()
            .map(|e| (e["id"].as_str().unwrap().to_owned(), e.clone()))
            .collect();
        let f: Map<String, Value> = folders
            .iter()
            .map(|(id, name)| {
                (
                    (*id).to_owned(),
                    json!({"id": id, "name": name, "parent": null}),
                )
            })
            .collect();
        json!({"name": "Sunday", "parent": null, "holder": null, "items": [M1],
            "children": [], "rights": null, "entries": e, "folders": f, "layout": layout,
            "layout_at": at})
    }

    /// An entry only one campus changed is as that campus has it; one both changed is
    /// kept twice, the second right after the first and saying whose second it is, the
    /// same whichever campus merges; one a campus took away that the other changed stays.
    #[test]
    fn entries_changed_at_two_campuses_are_both_kept() {
        let base = rich(
            &[entry(E1, "One"), entry(E2, "Two"), entry(E3, "Three")],
            &[],
            json!({"": [E1, M1, E2, E3]}),
            10,
        );
        let mine = rich(
            &[
                entry(E1, "One here"),
                entry(E2, "Two here"),
                entry(E3, "Three"),
            ],
            &[],
            json!({"": [E1, M1, E2, E3]}),
            10,
        );
        let theirs = rich(
            &[entry(E1, "One"), entry(E2, "Two there")],
            &[],
            json!({"": [E1, M1, E2]}),
            10,
        );
        let got = merge_sets(&base, &mine, &theirs);
        // Changed here only: as here. Taken away there, untouched here: gone.
        assert_eq!(got["entries"][E1]["name"], "One here");
        assert!(got["entries"].get(E3).is_none());
        // Changed at both: theirs under its id, this one's as its second.
        assert_eq!(got["entries"][E2]["name"], "Two there");
        let second = got["entries"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, e)| e["conflict_of"] == E2)
            .map(|(id, e)| (id.clone(), e.clone()))
            .expect("the second");
        assert_eq!(second.1["name"], "Two here");
        assert_eq!(second.1["id"], second.0.as_str());
        assert!(index::is_id(&second.0));
        assert_eq!(got["layout"][""], json!([E1, M1, E2, second.0]));
        // The same second at the campus that merges the other way round, and taken a
        // second time nothing more is made.
        let (again, _) = merge_entries(&base, &mine, &theirs);
        assert!(again.contains_key(&second.0));
        assert_eq!(merge_sets(&got, &got, &got)["entries"], got["entries"]);
        // Taken away here, changed there: stays as changed.
        let gone_here = rich(&[entry(E1, "One")], &[], json!({"": [E1, M1]}), 10);
        let got = merge_sets(&base, &gone_here, &theirs);
        assert_eq!(got["entries"][E2]["name"], "Two there");
        assert!(
            got["entries"]
                .as_object()
                .unwrap()
                .values()
                .all(|e| e["conflict_of"].is_null())
        );
    }

    /// [`rich`] with when each thing was put where it is and each list's order given:
    /// `at` for all but those in `placed` and `ordered`.
    fn timed(
        entries: &[Value],
        folders: &[(&str, &str)],
        layout: Value,
        at: u64,
        placed: Value,
        ordered: Value,
    ) -> Value {
        let mut v = rich(entries, folders, layout, at);
        let lists = lists(&v);
        let mut p: Map<String, Value> = lists
            .values()
            .flatten()
            .map(|id| (id.clone(), json!(at)))
            .collect();
        let mut o: Map<String, Value> = lists.keys().map(|l| (l.clone(), json!(at))).collect();
        p.extend(placed.as_object().cloned().unwrap_or_default());
        o.extend(ordered.as_object().cloned().unwrap_or_default());
        let newest = p.values().chain(o.values()).filter_map(Value::as_u64).max();
        v["layout_at"] = json!(newest.unwrap_or(at).max(at));
        v["placed"] = Value::Object(p);
        v["ordered"] = Value::Object(o);
        v
    }

    /// Where a thing is merges by the thing: a move into a folder at one campus holds
    /// through a newer order from the other; the same thing moved at both goes where it
    /// was put last; each list's order is the one given last; a folder taken away stays
    /// away unless the other side gave it something since; two moves that would put a
    /// folder under itself: the older undone. The same whichever campus merges.
    #[test]
    fn where_a_thing_is_merges_by_the_thing() {
        let es = [entry(E1, "One"), entry(E2, "Two")];
        let fs = [(F1, "Songs")];
        let none = || json!({});
        let base = timed(
            &es,
            &fs,
            json!({"": [F1, M1, E1, E2], F1: []}),
            10,
            none(),
            none(),
        );
        // Here: an entry moved into the folder. There, later: the top's order given.
        let mine = timed(
            &es,
            &fs,
            json!({"": [F1, M1, E2], F1: [E1]}),
            10,
            json!({E1: 20}),
            none(),
        );
        let theirs = timed(
            &es,
            &fs,
            json!({"": [E2, E1, M1, F1], F1: []}),
            10,
            none(),
            json!({"": 30}),
        );
        for got in [
            merge_sets(&base, &mine, &theirs),
            merge_sets(&base, &theirs, &mine),
        ] {
            assert_eq!(got["layout"], json!({"": [E2, M1, F1], F1: [E1]}));
            assert_eq!(got["placed"][E1], 20);
            assert_eq!(got["ordered"][""], 30);
            assert_eq!(got["layout_at"], 30);
            assert_eq!(got["folders"][F1]["name"], "Songs");
        }
        // The same entry moved at both: where it was put last.
        let fs2 = [(F1, "Songs"), (F2, "Readings")];
        let base2 = timed(
            &es,
            &fs2,
            json!({"": [F1, F2, M1, E1, E2], F1: [], F2: []}),
            10,
            none(),
            none(),
        );
        let a = timed(
            &es,
            &fs2,
            json!({"": [F1, F2, M1, E2], F1: [E1], F2: []}),
            10,
            json!({E1: 20}),
            none(),
        );
        let b = timed(
            &es,
            &fs2,
            json!({"": [F1, F2, M1, E2], F1: [], F2: [E1]}),
            10,
            json!({E1: 25}),
            none(),
        );
        for got in [merge_sets(&base2, &a, &b), merge_sets(&base2, &b, &a)] {
            assert_eq!(got["layout"][F2], json!([E1]));
            assert_eq!(got["layout"][F1], json!([]));
        }
        // A folder taken away there (what it held moved up), while here it was given an
        // entry: kept, with that entry; what the other side moved up stays up.
        let held = timed(
            &es,
            &fs,
            json!({"": [F1, M1, E2], F1: [E1]}),
            10,
            none(),
            none(),
        );
        let given = timed(
            &es,
            &fs,
            json!({"": [F1, M1], F1: [E1, E2]}),
            10,
            json!({E2: 20}),
            none(),
        );
        let away = timed(
            &es,
            &[],
            json!({"": [E1, M1, E2]}),
            10,
            json!({E1: 30}),
            json!({"": 30}),
        );
        for got in [
            merge_sets(&held, &given, &away),
            merge_sets(&held, &away, &given),
        ] {
            assert_eq!(got["layout"], json!({"": [E1, M1, F1], F1: [E2]}));
        }
        // Untouched here: it stays away, and what it held is where the other side put it.
        let got = merge_sets(&held, &held, &away);
        assert_eq!(got["folders"], json!({}));
        assert_eq!(got["layout"], json!({"": [E1, M1, E2]}));
        // Each folder put under the other: the older move undone.
        let under = |f: &str, into: &str, at: u64| {
            let mut l = json!({"": [M1, E1, E2], F1: [], F2: []});
            l[into] = json!([f]);
            let top = if f == F1 { F2 } else { F1 };
            l[""] = json!([top, M1, E1, E2]);
            timed(&es, &fs2, l, 10, json!({f: at}), none())
        };
        let flat = timed(
            &es,
            &fs2,
            json!({"": [F1, F2, M1, E1, E2], F1: [], F2: []}),
            10,
            none(),
            none(),
        );
        let (a, b) = (under(F1, F2, 20), under(F2, F1, 30));
        for got in [merge_sets(&flat, &a, &b), merge_sets(&flat, &b, &a)] {
            assert_eq!(got["layout"][F1], json!([F2]));
            assert_eq!(got["layout"][F2], json!([]));
            assert!(strs(&got["layout"][""]).contains(&F1.to_owned()));
            assert_eq!(got["folders"][F2]["parent"], F1);
        }
        // What one side made while the other gave an order: kept, after what was ordered.
        let more = [entry(E1, "One"), entry(E2, "Two"), entry(E3, "Three")];
        let made = timed(
            &more,
            &fs,
            json!({"": [F1, M1, E1, E2, E3], F1: []}),
            10,
            json!({E3: 20}),
            none(),
        );
        let turned = timed(
            &es,
            &fs,
            json!({"": [E2, E1, M1, F1], F1: []}),
            10,
            none(),
            json!({"": 30}),
        );
        for got in [
            merge_sets(&base, &made, &turned),
            merge_sets(&base, &turned, &made),
        ] {
            assert_eq!(got["layout"][""], json!([E2, E1, M1, F1, E3]));
        }
        // A set of media items alone merges as it always did: no layout made for it.
        let plain = |items: Value| {
            json!({"name": "P", "parent": null, "holder": null,
            "items": items, "children": [], "rights": null})
        };
        let got = merge_sets(
            &plain(json!([M1])),
            &plain(json!([M1, E1])),
            &plain(json!([M1])),
        );
        assert_eq!(got, plain(json!([M1, E1])));
    }

    /// A choice between an entry kept twice travels: the entry as chosen, its second
    /// gone; of two choices the newer holds.
    #[test]
    fn a_choice_for_an_entry_kept_twice_travels() {
        let second = "00000000000000e9";
        let mut s = entry(second, "Two here");
        s["conflict_of"] = json!(E2);
        let base = rich(
            &[entry(E2, "Two there"), s],
            &[],
            json!({"": [E2, second, M1]}),
            10,
        );
        let chose = |name: &str, at: u64| {
            let mut e = entry(E2, name);
            e["chosen_at"] = json!(at);
            rich(&[e], &[], json!({"": [E2, M1]}), 10)
        };
        // Chosen at one campus only: as chosen, at both.
        let got = merge_sets(&base, &chose("Two here", 20), &base);
        assert_eq!(got["entries"][E2]["name"], "Two here");
        assert!(got["entries"].get(second).is_none());
        assert_eq!(got["layout"][""], json!([E2, M1]));
        // Chosen at both, each its way: the newer choice, and no second again.
        let (a, b) = (chose("Two here", 20), chose("Two there", 30));
        for got in [merge_sets(&base, &a, &b), merge_sets(&base, &b, &a)] {
            assert_eq!(got["entries"][E2]["name"], "Two there");
            assert_eq!(got["entries"].as_object().unwrap().len(), 1);
        }
    }

    /// A set's entries, folders and layout travel with it, an entry's item as an item
    /// of the set does; an entry changed at both campuses is kept twice at both, the
    /// same; a folder's newest order holds at both, what the other campus made put at
    /// its end, and the campus whose order was dropped is told.
    #[test]
    fn entries_folders_and_layout_between_campuses() {
        let (la, lb, place) = (dir("rich-a"), dir("rich-b"), dir("rich-place"));
        std::fs::write(la.join("Loop.mp4"), b"loop").unwrap();
        std::fs::write(la.join("Deck.bin"), b"a presentation").unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let entry = |id: &str, name: &str, item: Option<&str>| index::SetEntry {
            id: id.to_owned(),
            kind: "presentation".to_owned(),
            name: name.to_owned(),
            item: item.map(str::to_owned),
            rev: 1,
            ..Default::default()
        };
        let (l, deck, top) = {
            let mut ix = a.ix.lock_ok();
            let l = id_of(&ix, "Loop.mp4");
            let deck = id_of(&ix, "Deck.bin");
            let top = make_set(&mut ix, "Sunday", &[&l]);
            let s = ix.sets.get_mut(&top).unwrap();
            s.entries
                .insert(E1.into(), entry(E1, "Welcome", Some(&deck)));
            s.entries.insert(E2.into(), entry(E2, "Songs", None));
            s.folders.insert(
                F1.into(),
                index::SetFolder {
                    id: F1.into(),
                    name: "First half".into(),
                    parent: None,
                    ..Default::default()
                },
            );
            s.layout = [
                (String::new(), vec![F1.to_owned(), l.clone()]),
                (F1.to_owned(), vec![E1.to_owned(), E2.to_owned()]),
            ]
            .into();
            s.layout_at = 100;
            s.settle();
            (l, deck, top)
        };
        for c in [&a, &b] {
            c.sync
                .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(false))
                .unwrap();
        }
        let rounds = || {
            for _ in 0..3 {
                a.round();
                b.round();
            }
        };
        rounds();
        {
            let ix = b.ix.lock_ok();
            let s = &ix.sets[&top];
            assert_eq!(s.entries[E1].name, "Welcome");
            assert_eq!(s.entries[E1].item.as_deref(), Some(deck.as_str()));
            assert_eq!(s.folders[F1].name, "First half");
            assert_eq!(s.layout[""], [F1.to_owned(), l.clone()]);
            assert_eq!(s.layout[F1], [E1, E2]);
            assert_eq!(s.items, std::slice::from_ref(&l));
            // The entry's content came as an item of the set does.
            assert!(ix.get(&deck).is_some());
        }
        assert_eq!(
            std::fs::read(lb.join("Sunday/Deck.bin")).unwrap(),
            b"a presentation"
        );
        // Nothing more to say on either side: the sets are agreed.
        let agreed = |c: &Campus| set_json(&c.ix.lock_ok().sets[&top]);
        assert_eq!(agreed(&a), agreed(&b));

        // The same entry renamed at both, each its own way.
        a.ix.lock_ok()
            .sets
            .get_mut(&top)
            .unwrap()
            .entries
            .get_mut(E1)
            .unwrap()
            .name = "Welcome (north)".into();
        b.ix.lock_ok()
            .sets
            .get_mut(&top)
            .unwrap()
            .entries
            .get_mut(E1)
            .unwrap()
            .name = "Welcome (south)".into();
        rounds();
        assert_eq!(agreed(&a), agreed(&b));
        let second = {
            let ix = a.ix.lock_ok();
            let s = &ix.sets[&top];
            let second = s
                .entries
                .values()
                .find(|e| e.conflict_of.as_deref() == Some(E1))
                .expect("kept twice")
                .clone();
            let names = [s.entries[E1].name.as_str(), second.name.as_str()];
            assert!(names.contains(&"Welcome (north)") && names.contains(&"Welcome (south)"));
            // Right after the first, in its folder.
            assert_eq!(s.layout[F1], [E1, second.id.as_str(), E2]);
            second.id
        };
        // Said at each campus, for whoever picks.
        for c in [&a, &b] {
            let (changes, _, _) = c.ix.lock_ok().changes(0);
            assert!(
                changes.iter().any(
                    |x| x
                        .detail
                        .as_ref()
                        .is_some_and(|d| d["conflicts"][0]["id"] == json!(second)
                            && d["conflicts"][0]["conflict_of"].is_string()
                            && d["added"][0]["id"] == json!(second)
                            && d["added"][0]["rev"].is_u64())
                ),
                "no conflict said"
            );
        }
        // The second holds the change of the campus with the higher id, and says so, by
        // name, at each campus.
        let campus = |c: &Campus| c.sync.state.lock_ok().campus.clone();
        let (hi, hi_name) = if campus(&a) > campus(&b) {
            (campus(&a), "North")
        } else {
            (campus(&b), "South")
        };
        for c in [&a, &b] {
            let ix = c.ix.lock_ok();
            let e = &ix.sets[&top].entries[&second];
            assert_eq!(e.name, format!("Welcome ({})", hi_name.to_lowercase()));
            assert_eq!(
                ix.entry_json(e)["conflict_by"],
                // (`at` null: entries made without a time of change.)
                json!({"campus": hi, "name": hi_name, "at": null})
            );
            assert!(
                ix.entry_json(&ix.sets[&top].entries[E1])
                    .get("conflict_by")
                    .is_none()
            );
        }

        // South turns the folder's order round; North, earlier, adds an entry to it
        // and gives its order too.
        {
            let mut ix = a.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            s.entries.insert(E3.into(), entry(E3, "Reading", None));
            s.layout.get_mut(F1).unwrap().insert(0, E3.to_owned());
            s.settle();
            s.set_placed(E3, 200);
            s.set_ordered(F1, 200);
        }
        {
            let mut ix = b.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            s.layout.get_mut(F1).unwrap().reverse();
            s.settle();
            s.set_ordered(F1, 300);
        }
        rounds();
        assert_eq!(agreed(&a), agreed(&b));
        {
            let ix = a.ix.lock_ok();
            let s = &ix.sets[&top];
            // South's order of the folder, North's new entry at its end.
            assert_eq!(s.layout[F1], [E2, second.as_str(), E1, E3]);
            assert_eq!(s.layout_at, 300);
            // North, whose order of that folder was dropped, is told whose holds.
            let (changes, _, _) = ix.changes(0);
            let told = changes
                .iter()
                .filter_map(|x| x.detail.as_ref())
                .find(|d| d["what"] == "layout" && !d["replaced"].is_null())
                .expect("the dropped layout said");
            assert_eq!(
                told["replaced"],
                json!({"at": 200, "by": {"campus": campus(&b), "name": "South"}, "folder": F1})
            );
        }
        // South's own layout held: nothing dropped there.
        let (changes, _, _) = b.ix.lock_ok().changes(0);
        assert!(
            !changes
                .iter()
                .filter_map(|x| x.detail.as_ref())
                .any(|d| !d["replaced"].is_null())
        );
    }
    /// A set another campus changed tells what changed, as a change made here does:
    /// the entries added, removed and changed, the things put in another list, the lists
    /// ordered anew and the folders changed, each before the set's `synced`. A pass that
    /// changes nothing here tells nothing.
    #[test]
    fn a_set_changed_elsewhere_tells_what_changed() {
        const E4: &str = "00000000000000e4";
        let (_la, _lb, _p, a, b, top) = folder_pair("told", [false, false]);
        let entry = |id: &str, name: &str| index::SetEntry {
            id: id.to_owned(),
            kind: "song".to_owned(),
            name: name.to_owned(),
            rev: 1,
            ..Default::default()
        };
        let l = {
            let mut ix = a.ix.lock_ok();
            let l = id_of(&ix, "Loop.mp4");
            // (A third entry in the folder first.)
            let s = ix.sets.get_mut(&top).unwrap();
            let was = s.layout.clone();
            s.entries.insert(E3.into(), entry(E3, "Reading"));
            s.layout.get_mut(F1).unwrap().push(E3.to_owned());
            let t = s.time_now();
            s.stamp_since(&was, t);
            s.settle();
            l
        };
        both(&a, &b);
        assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2, E3]);
        assert_eq!(
            b.ix.lock_ok().sets[&top].layout[""],
            [F1.to_owned(), l.clone()]
        );

        // North renames E2, adds E4, deletes E1, moves E3 to the top, turns the top's
        // order round and renames the folder.
        let mark = |c: &Campus| c.ix.lock_ok().seq();
        let from_b = mark(&b);
        {
            let mut ix = a.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            let was = s.layout.clone();
            s.entries.get_mut(E2).unwrap().name = "Songs (new)".into();
            s.entries.insert(E4.into(), entry(E4, "Prayer"));
            s.entries.remove(E1);
            s.layout.insert(F1.to_owned(), vec![E2.to_owned()]);
            s.layout.insert(
                String::new(),
                vec![l.clone(), F1.to_owned(), E4.to_owned(), E3.to_owned()],
            );
            let t = s.time_now();
            let f = s.folders.get_mut(F1).unwrap();
            f.name = "Opening".into();
            f.changed = t;
            s.stamp_since(&was, t);
            s.settle();
        }
        both(&a, &b);
        {
            let ix = b.ix.lock_ok();
            let s = &ix.sets[&top];
            assert_eq!(
                s.layout[""],
                [l.clone(), F1.to_owned(), E4.to_owned(), E3.to_owned()]
            );
            assert_eq!(s.folders[F1].name, "Opening");
        }
        let told = |c: &Campus, since: u64| -> Vec<Value> {
            let (changes, _, _) = c.ix.lock_ok().changes(since);
            changes
                .into_iter()
                .filter(|x| x.kind == "set_changed" && x.id == top)
                .filter_map(|x| x.detail)
                .collect()
        };
        let ev = told(&b, from_b);
        let whats: Vec<&str> = ev.iter().filter_map(|d| d["what"].as_str()).collect();
        assert_eq!(whats.last(), Some(&"synced"), "{ev:?}");
        // Each told before a `synced`.
        let last_synced = whats.iter().rposition(|w| *w == "synced").unwrap();
        assert!(
            whats
                .iter()
                .enumerate()
                .all(|(i, w)| !matches!(*w, "entries" | "layout") || i < last_synced),
            "{ev:?}"
        );
        let ids = |what: &str, k: &str, sub: Option<&str>| -> BTreeSet<String> {
            ev.iter()
                .filter(|d| d["what"] == what)
                .flat_map(|d| {
                    let v = match sub {
                        Some(f) => &d[f][k],
                        None => &d[k],
                    };
                    v.as_array().cloned().unwrap_or_default()
                })
                .filter_map(|x| x.as_str().or(x["id"].as_str()).map(str::to_owned))
                .collect()
        };
        let set =
            |ids: &[&str]| -> BTreeSet<String> { ids.iter().map(|i| (*i).to_owned()).collect() };
        assert_eq!(ids("entries", "added", None), set(&[E4]), "{ev:?}");
        assert_eq!(ids("entries", "removed", None), set(&[E1]), "{ev:?}");
        assert_eq!(ids("entries", "changed", None), set(&[E2]), "{ev:?}");
        assert_eq!(ids("layout", "moved", None), set(&[E3]), "{ev:?}");
        assert_eq!(ids("layout", "ordered", None), set(&[""]), "{ev:?}");
        assert_eq!(
            ids("layout", "changed", Some("folders")),
            set(&[F1]),
            "{ev:?}"
        );
        assert!(ids("layout", "added", Some("folders")).is_empty(), "{ev:?}");
        assert!(
            ids("layout", "removed", Some("folders")).is_empty(),
            "{ev:?}"
        );
        // An entry changed says its new `rev`.
        let changed = ev
            .iter()
            .find(|d| d["what"] == "entries")
            .map(|d| d["changed"][0]["rev"].clone());
        assert_eq!(
            changed,
            Some(json!(b.ix.lock_ok().sets[&top].entries[E2].rev))
        );

        // Nothing changed: nothing told.
        let (from_a, from_b) = (mark(&a), mark(&b));
        both(&a, &b);
        assert!(told(&a, from_a).is_empty() && told(&b, from_b).is_empty());
    }

    /// Two campuses syncing `Easter` with `Welcome.mp4` and `Outro.mp4`, deletes as
    /// `local` says at each: the campuses, the items' ids, the set's.
    fn pair(t: &str, local: [bool; 2]) -> (TempDir, TempDir, TempDir, Campus, Campus, [String; 3]) {
        let (la, lb, place) = (
            dir(&format!("{t}-a")),
            dir(&format!("{t}-b")),
            dir(&format!("{t}-place")),
        );
        std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
        std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let (w, o, top) = {
            let mut ix = a.ix.lock_ok();
            let (w, o) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Outro.mp4"));
            let top = make_set(&mut ix, "Easter", &[&w, &o]);
            (w, o, top)
        };
        for (c, local) in [(&a, local[0]), (&b, local[1])] {
            c.sync
                .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(local))
                .unwrap();
        }
        both(&a, &b);
        (la, lb, place, a, b, [w, o, top])
    }

    fn both(a: &Campus, b: &Campus) {
        for _ in 0..3 {
            a.round();
            b.round();
        }
    }

    /// Deletes staying local at both campuses: an item deleted at one stays at the
    /// other, which is told; the other's later change does not bring it back; put back
    /// from the trash, it comes as the other has it now.
    #[test]
    fn a_delete_stays_at_its_campus() {
        let (_la, lb, _p, a, b, [w, o, top]) = pair("local", [true, true]);
        assert_eq!(a.sync.status()["sets"][0]["deletes"], "local");
        a.ix.lock_ok().delete(&o, "x").unwrap();
        both(&a, &b);
        {
            let ix = b.ix.lock_ok();
            assert!(ix.get(&o).is_some() && ix.trash().is_empty());
            assert_eq!(ix.sets[&top].items, vec![w.clone(), o.clone()]);
            assert!(lb.join("Easter/Outro.mp4").exists());
        }
        let g = b.sync.gone_at(&o).expect("told");
        assert_eq!(g[0]["name"], "North");
        assert!(
            b.sync.item_state(&o).is_none(),
            "neither failed nor a choice"
        );
        assert_eq!(b.sync.status()["sets"][0]["gone_elsewhere"], 1);
        let left = a.sync.left(&top).unwrap();
        assert_eq!(
            (left.len(), &left[0]["id"], &left[0]["what"]),
            (1, &json!(o), &json!("item"))
        );
        assert_eq!(left[0]["name"], "Outro.mp4");

        // Changed where it stayed: not back where it was deleted.
        b.ix.lock_ok().items.get_mut(&o).unwrap().title = "The end".into();
        both(&a, &b);
        assert!(a.ix.lock_ok().get(&o).is_none());
        assert!(b.sync.item_state(&o).is_none());

        // Put back from the trash: as the other campus has it now, and said there.
        a.ix.lock_ok().restore(&o).unwrap();
        both(&a, &b);
        assert_eq!(a.ix.lock_ok().get(&o).unwrap().title, "The end");
        assert!(a.sync.left(&top).unwrap().is_empty());
        assert!(b.sync.gone_at(&o).is_none());
        // And synced again from then on.
        a.ix.lock_ok().items.get_mut(&o).unwrap().title = "Goodbye".into();
        both(&a, &b);
        assert_eq!(b.ix.lock_ok().get(&o).unwrap().title, "Goodbye");
        assert!(b.sync.item_state(&o).is_none());
    }

    /// Deletes staying local: a media item taken out of a set at one campus stays in
    /// the set at the other, and is shared as an item as before; taken again, it is in
    /// the set again where the other has it; taken out for every campus, it leaves the
    /// set at both.
    #[test]
    fn an_item_taken_out_of_a_set_is_out_at_its_campus_only() {
        let (_la, _lb, _p, a, b, [w, o, top]) = pair("out-here", [true, true]);
        let take_out = |c: &Campus| {
            let mut ix = c.ix.lock_ok();
            ix.sets.get_mut(&top).unwrap().items.retain(|i| *i != o);
        };
        let items = |c: &Campus| c.ix.lock_ok().sets[&top].items.clone();
        take_out(&a);
        both(&a, &b);
        assert_eq!(items(&a), vec![w.clone()]);
        assert_eq!(items(&b), vec![w.clone(), o.clone()]);
        assert!(b.sync.gone_at(&o).is_none(), "the item itself is at both");
        let left = a.sync.left(&top).unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0]["what"], "set_item");
        assert_eq!(left[0]["name"], "Outro.mp4");
        let key = left[0]["id"].as_str().unwrap().to_owned();

        // The other campus's change of the set does not bring it back; the item's own
        // changes still travel, both ways.
        {
            let mut ix = b.ix.lock_ok();
            ix.sets.get_mut(&top).unwrap().items.reverse();
            ix.items.get_mut(&o).unwrap().title = "The end".into();
        }
        both(&a, &b);
        assert_eq!(items(&a), vec![w.clone()]);
        assert_eq!(items(&b), vec![o.clone(), w.clone()]);
        assert_eq!(a.ix.lock_ok().get(&o).unwrap().title, "The end");
        a.ix.lock_ok().items.get_mut(&o).unwrap().title = "Goodbye".into();
        both(&a, &b);
        assert_eq!(b.ix.lock_ok().get(&o).unwrap().title, "Goodbye");
        assert!(a.sync.item_state(&o).is_none() && b.sync.item_state(&o).is_none());
        assert_eq!(a.sync.left(&top).unwrap().len(), 1);

        // Taken again: in the set where the other campus has it now.
        let n = a.sync.rejoin(&mut a.ix.lock_ok(), &top, &[key]).unwrap();
        assert_eq!(n, 1);
        both(&a, &b);
        assert_eq!(items(&a), vec![o.clone(), w.clone()]);
        assert_eq!(items(&b), vec![o.clone(), w.clone()]);
        assert!(a.sync.left(&top).unwrap().is_empty());

        // Taken out for every campus: out of the set at both.
        a.sync.everywhere(&[out_key(&top, &o)]);
        take_out(&a);
        both(&a, &b);
        assert_eq!(items(&a), vec![w.clone()]);
        assert_eq!(items(&b), vec![w.clone()]);
        assert!(a.sync.left(&top).unwrap().is_empty());
        assert!(b.ix.lock_ok().get(&o).is_some(), "only out of the set");
    }

    /// The same in a set with folders and entries: the item keeps its place in the
    /// other campus's layout, that campus's later changes come without it, and putting
    /// it into the set again by hand ends it.
    #[test]
    fn an_item_taken_out_of_a_laid_out_set_keeps_its_place_elsewhere() {
        let (_la, _lb, _p, a, b, top) = folder_pair("out-layout", [true, true]);
        let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
        let top_list = |c: &Campus| c.ix.lock_ok().sets[&top].layout[""].clone();
        {
            let mut ix = a.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            s.items.clear();
            s.settle();
        }
        both(&a, &b);
        assert_eq!(top_list(&a), vec![F1.to_owned()]);
        assert_eq!(top_list(&b), vec![F1.to_owned(), l.clone()]);
        assert_eq!(b.ix.lock_ok().sets[&top].items, vec![l.clone()]);
        assert_eq!(a.sync.left(&top).unwrap().len(), 1);

        // A change made where it stayed comes without it.
        {
            let mut ix = b.ix.lock_ok();
            let e = ix.sets.get_mut(&top).unwrap().entries.get_mut(E1).unwrap();
            e.name = "Hello".into();
            e.rev += 1;
        }
        both(&a, &b);
        assert_eq!(a.ix.lock_ok().sets[&top].entries[E1].name, "Hello");
        assert!(a.ix.lock_ok().sets[&top].items.is_empty());
        assert_eq!(top_list(&a), vec![F1.to_owned()]);
        assert_eq!(top_list(&b), vec![F1.to_owned(), l.clone()]);

        // Put into the set again by hand: nothing kept of it, and shared as it is.
        {
            let mut ix = a.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            s.items.push(l.clone());
            s.layout
                .entry(String::new())
                .or_default()
                .insert(0, l.clone());
            s.settle();
        }
        both(&a, &b);
        assert!(a.sync.left(&top).unwrap().is_empty());
        assert_eq!(top_list(&a), vec![l.clone(), F1.to_owned()]);
        assert_eq!(top_list(&b), top_list(&a));
    }

    /// Two campuses with a set of two entries in a folder and one media item beside
    /// it, synced with deletes as `local` says at each.
    fn folder_pair(
        t: &str,
        local: [bool; 2],
    ) -> (TempDir, TempDir, TempDir, Campus, Campus, String) {
        let (la, lb, place) = (
            dir(&format!("{t}-a")),
            dir(&format!("{t}-b")),
            dir(&format!("{t}-place")),
        );
        std::fs::write(la.join("Loop.mp4"), b"loop").unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let entry = |id: &str, name: &str| index::SetEntry {
            id: id.to_owned(),
            kind: "song".to_owned(),
            name: name.to_owned(),
            rev: 1,
            ..Default::default()
        };
        let top = {
            let mut ix = a.ix.lock_ok();
            let l = id_of(&ix, "Loop.mp4");
            let top = make_set(&mut ix, "Sunday", &[&l]);
            let s = ix.sets.get_mut(&top).unwrap();
            s.entries.insert(E1.into(), entry(E1, "Welcome"));
            s.entries.insert(E2.into(), entry(E2, "Songs"));
            s.folders.insert(
                F1.into(),
                index::SetFolder {
                    id: F1.into(),
                    name: "First half".into(),
                    ..Default::default()
                },
            );
            s.layout = [
                (String::new(), vec![F1.to_owned(), l]),
                (F1.to_owned(), vec![E1.to_owned(), E2.to_owned()]),
            ]
            .into();
            s.layout_at = 100;
            s.settle();
            top
        };
        for (c, local) in [(&a, local[0]), (&b, local[1])] {
            c.sync
                .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(local))
                .unwrap();
        }
        both(&a, &b);
        assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2]);
        (la, lb, place, a, b, top)
    }

    /// Folder `f` of set `top` deleted as the library deletes one: what it holds a level
    /// up, in its place.
    fn delete_folder(c: &Campus, top: &str, f: &str) {
        let mut ix = c.ix.lock_ok();
        let s = ix.sets.get_mut(top).unwrap();
        let was = s.layout.clone();
        let held = s.layout.remove(f).unwrap_or_default();
        s.folders.remove(f);
        let root = s.layout.entry(String::new()).or_default();
        let at = root.iter().position(|x| x == f).unwrap();
        root.splice(at..=at, held);
        let t = s.time_now();
        s.stamp_since(&was, t);
        s.settle();
    }

    /// An entry changed at both campuses and kept twice is settled by a choice made at
    /// either, whichever content it takes: one entry at both, the second gone, also
    /// where deletes stay at their campus.
    #[test]
    fn a_choice_made_by_request_settles_the_pair_at_both() {
        for n in 0..32 {
            let take = if n % 2 == 0 { "theirs" } else { "mine" };
            let at_b = n % 4 < 2;
            // (Settled by two rounds first, or chosen as soon as the pair is there;
            // the name changed, or the program's data.)
            let (rounds, data) = (1 + (n / 4) % 2, n % 16 >= 8);
            // (With something deleted at one campus before, and kept at the other.)
            let before = n >= 16;
            let (_la, _lb, _p, a, b, top) = folder_pair(&format!("choose-{n}"), [true, true]);
            if before {
                {
                    let mut ix = a.ix.lock_ok();
                    let s = ix.sets.get_mut(&top).unwrap();
                    s.entries.remove(E2);
                    s.settle();
                }
                both(&a, &b);
                assert!(b.ix.lock_ok().sets[&top].entries.contains_key(E2));
            }
            for (c, name) in [(&a, "North's"), (&b, "South's")] {
                let mut ix = c.ix.lock_ok();
                let e = ix.sets.get_mut(&top).unwrap().entries.get_mut(E1).unwrap();
                if data {
                    e.data = Some(json!({ "key": name }));
                } else {
                    e.name = name.into();
                }
                e.rev += 1;
            }
            for _ in 0..rounds {
                both(&a, &b);
            }
            let seconds = |c: &Campus| -> Vec<String> {
                c.ix.lock_ok().sets[&top]
                    .entries
                    .values()
                    .filter(|e| e.conflict_of.is_some())
                    .map(|e| e.id.clone())
                    .collect()
            };
            assert_eq!(seconds(&a).len(), 1, "{n}");
            assert_eq!(seconds(&a), seconds(&b), "{n}");
            let c = if at_b { &b } else { &a };
            let who = crate::server::Caller::local(&json!({}));
            c.ix.lock_ok()
                .set_entry_choose(&who, &json!({"set": top, "id": E1, "take": take}))
                .unwrap();
            let chosen = c.ix.lock_ok().sets[&top].entries[E1].to_json();
            for _ in 0..3 {
                both(&a, &b);
            }
            for c in [&a, &b] {
                assert!(seconds(c).is_empty(), "{n}: {:?}", seconds(c));
                let now = c.ix.lock_ok().sets[&top].entries[E1].to_json();
                for k in ["name", "data"] {
                    assert_eq!(now[k], chosen[k], "{n}");
                }
            }
        }
    }

    /// Entry `e` of set `top` deleted as the library deletes one.
    fn remove_entry(c: &Campus, top: &str, e: &str) {
        let mut ix = c.ix.lock_ok();
        let s = ix.sets.get_mut(top).unwrap();
        s.entries.remove(e);
        s.settle();
    }

    /// A new folder `f` made first at the top of set `top`, entry `e` moved into it.
    fn new_folder_with(c: &Campus, top: &str, f: &str, e: &str) {
        let mut ix = c.ix.lock_ok();
        let s = ix.sets.get_mut(top).unwrap();
        let was = s.layout.clone();
        s.folders.insert(
            f.into(),
            index::SetFolder {
                id: f.into(),
                name: "Second half".into(),
                ..Default::default()
            },
        );
        for l in s.layout.values_mut() {
            l.retain(|x| x != e);
        }
        s.layout
            .entry(String::new())
            .or_default()
            .insert(0, f.to_owned());
        s.layout.insert(f.to_owned(), vec![e.to_owned()]);
        let t = s.time_now();
        s.set_folder_changed(f, t);
        s.stamp_since(&was, t);
        s.settle();
    }

    /// The order of set `top`'s top list turned round.
    fn turn_top(c: &Campus, top: &str) {
        let mut ix = c.ix.lock_ok();
        let s = ix.sets.get_mut(top).unwrap();
        let was = s.layout.clone();
        s.layout.entry(String::new()).or_default().reverse();
        let t = s.time_now();
        s.stamp_since(&was, t);
        s.settle();
    }

    /// The seconds of entries kept twice in set `top` at campus `c`.
    fn seconds_in(c: &Campus, top: &str) -> Vec<String> {
        c.ix.lock_ok().sets[top]
            .entries
            .values()
            .filter(|e| e.conflict_of.is_some())
            .map(|e| e.id.clone())
            .collect()
    }

    /// A choice for an entry kept twice settles the pair at both campuses, deletes staying
    /// local, whatever came before in the set: a campus that left the sync and came back,
    /// an entry deleted at one campus (and taken again), the folder the pair is in deleted
    /// at one, an item deleted at both, a new folder the entry was moved into (then
    /// deleted at the other campus), the layout changed just before the choice, all of
    /// those at once; the choice made once the pair is agreed, or at once, before the
    /// campus where the pair was just made has sent it. The first holds the change of the
    /// campus with the lower id, the second the other's.
    #[test]
    fn a_choice_settles_the_pair_whatever_came_before() {
        const HISTORIES: [&str; 9] = [
            "none",
            "relink",
            "rejoin",
            "entry_left",
            "folder_left",
            "deleted_both",
            "new_folder",
            "layout_late",
            "all",
        ];
        for (h, history) in HISTORIES.into_iter().enumerate() {
            for n in 0..8 {
                let take = if n % 2 == 0 { "first" } else { "second" };
                let at_b = n % 4 < 2;
                let at_once = n >= 4;
                let what = format!(
                    "{history}: {take} at {}{}",
                    if at_b { "South" } else { "North" },
                    if at_once { " at once" } else { "" }
                );
                let (_la, _lb, _p, a, b, top) =
                    folder_pair(&format!("history-{h}-{n}"), [true, true]);
                let has = |x: &str| history == x || history == "all";
                if has("entry_left") || history == "rejoin" {
                    remove_entry(&a, &top, E2);
                    both(&a, &b);
                    assert!(b.ix.lock_ok().sets[&top].entries.contains_key(E2), "{what}");
                }
                if history == "rejoin" {
                    a.sync
                        .rejoin(&mut a.ix.lock_ok(), &top, &[E2.to_owned()])
                        .unwrap();
                    both(&a, &b);
                    assert!(a.ix.lock_ok().sets[&top].entries.contains_key(E2), "{what}");
                }
                if has("relink") {
                    b.sync.link(&b.ix.lock_ok(), &top, None).unwrap();
                    b.sync
                        .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(true))
                        .unwrap();
                    both(&a, &b);
                }
                if has("deleted_both") {
                    let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
                    for c in [&a, &b] {
                        c.ix.lock_ok().delete(&l, "x").unwrap();
                    }
                    both(&a, &b);
                }
                if has("new_folder") {
                    new_folder_with(&a, &top, F2, E1);
                    both(&a, &b);
                    assert_eq!(b.ix.lock_ok().sets[&top].layout[F2], [E1], "{what}");
                }
                // (The folder the pair's first is in, deleted at one campus.)
                if history == "folder_left" {
                    delete_folder(&a, &top, F1);
                    both(&a, &b);
                }
                if history == "all" {
                    delete_folder(&b, &top, F2);
                    both(&a, &b);
                }
                // The pair: the entry changed at both.
                for (c, name) in [(&a, "North's"), (&b, "South's")] {
                    let mut ix = c.ix.lock_ok();
                    let e = ix.sets.get_mut(&top).unwrap().entries.get_mut(E1).unwrap();
                    e.name = name.into();
                    e.rev += 1;
                }
                let c = if at_b { &b } else { &a };
                if at_once {
                    // (North sends; South sends and makes the pair; North makes it.)
                    a.step();
                    b.step();
                    if !at_b {
                        a.step();
                    }
                    assert_eq!(seconds_in(c, &top).len(), 1, "{what}");
                } else {
                    both(&a, &b);
                    both(&a, &b);
                    assert_eq!(seconds_in(&a, &top).len(), 1, "{what}");
                    assert_eq!(seconds_in(&a, &top), seconds_in(&b, &top), "{what}");
                }
                if has("layout_late") {
                    turn_top(&a, &top);
                }
                let who = crate::server::Caller::local(&json!({}));
                c.ix.lock_ok()
                    .set_entry_choose(&who, &json!({"set": top, "id": E1, "take": take}))
                    .unwrap();
                let chosen = c.ix.lock_ok().sets[&top].entries[E1].name.clone();
                let campus = |c: &Campus| c.sync.state.lock_ok().campus.clone();
                let north_first = campus(&a) < campus(&b);
                let want = if (take == "first") == north_first {
                    "North's"
                } else {
                    "South's"
                };
                assert_eq!(chosen, want, "{what}");
                for _ in 0..3 {
                    both(&a, &b);
                }
                for c in [&a, &b] {
                    let s = seconds_in(c, &top);
                    assert!(s.is_empty(), "{what}: {s:?}");
                    assert_eq!(c.ix.lock_ok().sets[&top].entries[E1].name, chosen, "{what}");
                }
            }
        }
    }

    /// An item another campus changed while this one did too, its choice made at both
    /// campuses at once, each otherwise (each keeping its own, or each taking the
    /// other's): the choice of the campus with the lower id holds at both, nothing is
    /// left to choose, and a later change travels as ever.
    #[test]
    fn choices_made_at_both_at_once_end_the_same() {
        for theirs in [false, true] {
            let t = if theirs { "both-theirs" } else { "both-mine" };
            let (_la, _lb, _p, a, b, [w, _o, _top]) = pair(t, [true, true]);
            a.ix.lock_ok().items.get_mut(&w).unwrap().title = "North's".into();
            b.ix.lock_ok().items.get_mut(&w).unwrap().title = "South's".into();
            both(&a, &b);
            for c in [&a, &b] {
                assert_eq!(
                    c.sync.item_state(&w).unwrap()["state"],
                    "needs_choice",
                    "{t}"
                );
            }
            a.sync.choose(&mut a.ix.lock_ok(), &w, theirs).unwrap();
            b.sync.choose(&mut b.ix.lock_ok(), &w, theirs).unwrap();
            both(&a, &b);
            let title = |c: &Campus| c.ix.lock_ok().get(&w).unwrap().title.clone();
            let campus = |c: &Campus| c.sync.state.lock_ok().campus.clone();
            // (The lower id's choice: its own kept, or the other's taken.)
            let want = if (campus(&a) < campus(&b)) != theirs {
                "North's"
            } else {
                "South's"
            };
            for c in [&a, &b] {
                assert_eq!(title(c), want, "{t}");
                assert!(c.sync.item_state(&w).is_none(), "{t}");
            }
            // Where the other campus's choice held, it is told.
            let loser = if campus(&a) < campus(&b) { &b } else { &a };
            let (changes, _, _) = loser.ix.lock_ok().changes(0);
            assert!(
                changes.iter().any(|x| x.kind == "chosen"
                    && x.detail
                        .as_ref()
                        .is_some_and(|d| d["by"]["campus"].is_string())),
                "{t}"
            );
            // Settled: a later change travels as ever, from either side.
            a.ix.lock_ok().items.get_mut(&w).unwrap().title = "Welcome".into();
            both(&a, &b);
            assert_eq!(title(&b), "Welcome", "{t}");
            b.ix.lock_ok().items.get_mut(&w).unwrap().title = "Hello".into();
            both(&a, &b);
            assert_eq!(title(&a), "Hello", "{t}");
            assert!(
                a.sync.item_state(&w).is_none() && b.sync.item_state(&w).is_none(),
                "{t}"
            );
        }
    }

    /// The same, the choice made at one campus only, keeping its own: the other campus
    /// takes it and has nothing left to choose.
    #[test]
    fn a_choice_kept_at_one_campus_settles_the_other() {
        let (_la, _lb, _p, a, b, [w, _o, _top]) = pair("one-mine", [true, true]);
        a.ix.lock_ok().items.get_mut(&w).unwrap().title = "North's".into();
        b.ix.lock_ok().items.get_mut(&w).unwrap().title = "South's".into();
        both(&a, &b);
        assert_eq!(b.sync.item_state(&w).unwrap()["state"], "needs_choice");
        a.sync.choose(&mut a.ix.lock_ok(), &w, false).unwrap();
        both(&a, &b);
        for c in [&a, &b] {
            assert_eq!(c.ix.lock_ok().get(&w).unwrap().title, "North's");
            assert!(c.sync.item_state(&w).is_none());
        }
    }

    /// An item merged into a copy of it the synced set never held (a look found the copy)
    /// arrives as a merge: at the other campus too the item goes into the trash, its id
    /// answers as the copy's, the set's entry and its media items follow, and the copy's
    /// file comes.
    #[test]
    fn a_merge_into_a_copy_new_to_the_set_arrives_as_a_merge() {
        let (la, _lb, _p, a, b, [w, _o, top]) = pair("merge-copy", [true, true]);
        {
            let mut ix = a.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            s.entries.insert(
                E1.into(),
                index::SetEntry {
                    id: E1.into(),
                    kind: "song".into(),
                    name: "Welcome".into(),
                    item: Some(w.clone()),
                    rev: 1,
                    ..Default::default()
                },
            );
            s.settle();
        }
        both(&a, &b);
        assert_eq!(
            b.ix.lock_ok().sets[&top].entries[E1].item.as_deref(),
            Some(w.as_str())
        );
        std::fs::write(la.join("Welcome copy.mp4"), b"welcome").unwrap();
        a.look();
        let y = id_of(&a.ix.lock_ok(), "Welcome copy.mp4");
        let who = crate::server::Caller::local(&json!({}));
        let (merged, refused) =
            a.ix.lock_ok()
                .merge(&who, &y, std::slice::from_ref(&w), "x", None, true)
                .unwrap();
        assert_eq!(merged, std::slice::from_ref(&w), "{refused:?}");
        both(&a, &b);
        {
            let ix = b.ix.lock_ok();
            assert!(!ix.items.contains_key(&w), "still an item");
            assert!(ix.trash.contains_key(&w), "not in the trash");
            assert_eq!(ix.aliases.get(&w), Some(&y));
            assert_eq!(ix.get(&w).map(|e| e.id.clone()), Some(y.clone()));
            let s = &ix.sets[&top];
            assert_eq!(s.entries[E1].item.as_deref(), Some(y.as_str()));
            assert!(
                s.items.contains(&y) && !s.items.contains(&w),
                "{:?}",
                s.items
            );
            assert!(!ix.get(&y).unwrap().away, "the copy's file");
        }
        // Nothing goes back: the merge holds at both.
        both(&a, &b);
        for c in [&a, &b] {
            let ix = c.ix.lock_ok();
            assert_eq!(ix.aliases.get(&w), Some(&y));
            assert!(ix.items.contains_key(&y) && !ix.items.contains_key(&w));
        }
    }

    /// Deletes staying local: a folder deleted at one campus stays at the other with
    /// what it holds; what it held is a level up where it was deleted, also what the
    /// other campus puts into it later; the folder is not seen there again until it is
    /// taken again. A thing put elsewhere by hand after the delete travels.
    #[test]
    fn a_folder_deleted_stays_at_the_other_campus() {
        let (_la, _lb, _p, a, b, top) = folder_pair("folder-local", [true, true]);
        delete_folder(&a, &top, F1);
        both(&a, &b);
        {
            let ix = b.ix.lock_ok();
            let s = &ix.sets[&top];
            assert_eq!(s.folders[F1].name, "First half");
            assert_eq!(s.layout[F1], [E1, E2]);
            assert_eq!(s.layout[""].len(), 2);
            // (Said of it there: deleted at the other campus.)
            let said = ix.folder_json(&s.folders[F1]);
            assert!(said["gone_at"].is_array(), "{said}");
        }
        {
            let ix = a.ix.lock_ok();
            let s = &ix.sets[&top];
            assert!(s.folders.is_empty());
            assert_eq!(s.layout[""][..2], [E1.to_owned(), E2.to_owned()]);
        }
        let left = a.sync.left(&top).unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(
            (&left[0]["id"], &left[0]["what"]),
            (&json!(F1), &json!("folder"))
        );
        assert_eq!(left[0]["name"], "First half");
        // Renamed there, an entry made in it there, an entry changed here: the folder
        // is not seen here, the new entry is a level up here, the change arrives there
        // in the folder.
        {
            let mut ix = b.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            let was = s.layout.clone();
            s.folders.get_mut(F1).unwrap().name = "Opening".into();
            let t = s.time_now();
            s.set_folder_changed(F1, t);
            s.entries.insert(
                E3.into(),
                index::SetEntry {
                    id: E3.into(),
                    kind: "song".into(),
                    name: "Sermon".into(),
                    rev: 1,
                    ..Default::default()
                },
            );
            s.layout.get_mut(F1).unwrap().push(E3.into());
            s.stamp_since(&was, t);
            s.settle();
        }
        a.ix.lock_ok()
            .sets
            .get_mut(&top)
            .unwrap()
            .entries
            .get_mut(E1)
            .unwrap()
            .name = "Hello".into();
        both(&a, &b);
        {
            let ix = a.ix.lock_ok();
            let s = &ix.sets[&top];
            assert!(s.folders.is_empty(), "{:?}", s.folders);
            assert!(s.layout[""].contains(&E3.to_owned()), "{:?}", s.layout);
            assert_eq!(s.entries[E3].name, "Sermon");
        }
        {
            let ix = b.ix.lock_ok();
            let s = &ix.sets[&top];
            assert_eq!(s.layout[F1], [E1, E2, E3]);
            assert_eq!(s.entries[E1].name, "Hello");
            assert_eq!(s.folders[F1].name, "Opening");
        }
        // Nothing goes back and forth once both have what the other said.
        both(&a, &b);
        assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2, E3]);
        // Taken again: as the other campus has it now, with what it holds.
        assert_eq!(
            a.sync
                .rejoin(&mut a.ix.lock_ok(), &top, &[F1.to_owned()])
                .unwrap(),
            1
        );
        {
            let ix = a.ix.lock_ok();
            let s = &ix.sets[&top];
            assert_eq!(s.folders[F1].name, "Opening");
            assert_eq!(s.layout[F1], [E1, E2, E3]);
        }
        both(&a, &b);
        assert!(a.sync.left(&top).unwrap().is_empty());
        assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2, E3]);
        assert_eq!(a.ix.lock_ok().sets[&top].layout[F1], [E1, E2, E3]);
    }

    /// A folder deleted where deletes travel stays where they stay local, as that
    /// campus's own; a delete made for every campus crosses whatever the campuses' own
    /// deletes do, unless the campus it arrives at refuses those.
    #[test]
    fn a_delete_for_every_campus_crosses_unless_refused() {
        // Travelling there, local here: kept here.
        let (_la, _lb, _p, a, b, top) = folder_pair("folder-far", [false, true]);
        delete_folder(&a, &top, F1);
        both(&a, &b);
        assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2]);
        both(&a, &b);
        assert!(a.ix.lock_ok().sets[&top].folders.is_empty(), "not back");
        assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2]);

        // Local at both, the delete made for every campus: gone at both, and said.
        let (_la, _lb, _p, a, b, top) = folder_pair("everywhere", [true, true]);
        assert_eq!(b.sync.status()["sets"][0]["everywhere"], "accept");
        delete_folder(&a, &top, F1);
        a.ix.lock_ok()
            .sets
            .get_mut(&top)
            .unwrap()
            .entries
            .remove(E2);
        a.ix.lock_ok().sets.get_mut(&top).unwrap().settle();
        a.sync.everywhere(&[F1.to_owned(), E2.to_owned()]);
        both(&a, &b);
        {
            let ix = b.ix.lock_ok();
            let s = &ix.sets[&top];
            assert!(s.folders.is_empty(), "{:?}", s.folders);
            assert!(!s.entries.contains_key(E2));
            assert!(s.entries.contains_key(E1));
        }
        assert!(a.sync.left(&top).unwrap().is_empty());
        // The item too: into the trash there; put back, it is back there only.
        let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
        a.ix.lock_ok().delete(&l, "x").unwrap();
        a.sync.everywhere(std::slice::from_ref(&l));
        both(&a, &b);
        assert!(b.ix.lock_ok().get(&l).is_none());
        assert!(b.ix.lock_ok().trash().iter().any(|t| t.entry.id == l));
        b.ix.lock_ok().restore(&l).unwrap();
        both(&a, &b);
        assert!(b.ix.lock_ok().get(&l).is_some());
        assert!(a.ix.lock_ok().get(&l).is_none(), "back there only");
        assert_eq!(b.sync.gone_at(&l).expect("told")[0]["name"], "North");

        // Refused where it arrives: kept there as that campus's own.
        let (_la, _lb, _p, a, b, top) = folder_pair("everywhere-no", [true, true]);
        b.sync.take_everywhere(&top, false).unwrap();
        assert_eq!(b.sync.status()["sets"][0]["everywhere"], "refuse");
        delete_folder(&a, &top, F1);
        let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
        a.ix.lock_ok().delete(&l, "x").unwrap();
        a.sync.everywhere(&[F1.to_owned(), l.clone()]);
        both(&a, &b);
        assert_eq!(b.ix.lock_ok().sets[&top].layout[F1], [E1, E2]);
        assert!(b.ix.lock_ok().get(&l).is_some());
        assert_eq!(b.sync.gone_at(&l).expect("told")[0]["name"], "North");
        both(&a, &b);
        assert!(a.ix.lock_ok().sets[&top].folders.is_empty());
        assert!(a.ix.lock_ok().get(&l).is_none());
    }

    /// An entry whose item is held in use where a delete for every campus arrives
    /// stays there, with the folder it is in; the rest of what was deleted goes.
    #[test]
    fn an_entry_in_use_stays_through_a_delete_for_every_campus() {
        for local in [true, false] {
            let (_la, _lb, _p, a, b, top) = folder_pair(
                if local { "ev-used" } else { "ev-used-travel" },
                [local, local],
            );
            let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
            {
                let mut ix = a.ix.lock_ok();
                let e = ix.sets.get_mut(&top).unwrap().entries.get_mut(E2).unwrap();
                e.item = Some(l.clone());
                e.rev += 1;
            }
            both(&a, &b);
            assert_eq!(
                b.ix.lock_ok().mark("show", "add", std::slice::from_ref(&l)),
                Ok(1)
            );
            delete_folder(&a, &top, F1);
            {
                let mut ix = a.ix.lock_ok();
                let s = ix.sets.get_mut(&top).unwrap();
                s.entries.remove(E1);
                s.entries.remove(E2);
                s.settle();
            }
            a.sync
                .everywhere(&[F1.to_owned(), E1.to_owned(), E2.to_owned()]);
            both(&a, &b);
            both(&a, &b);
            {
                let ix = b.ix.lock_ok();
                let s = &ix.sets[&top];
                assert!(!s.entries.contains_key(E1), "local {local}");
                assert!(s.entries.contains_key(E2), "local {local}");
                assert_eq!(s.layout[F1], [E2], "local {local}");
                assert!(ix.far_gone.contains_key(E2));
            }
            let ix = a.ix.lock_ok();
            let s = &ix.sets[&top];
            assert!(
                s.folders.is_empty() && s.entries.is_empty(),
                "local {local}"
            );
        }
    }

    /// Either campus having deletes local is enough: the delete does not cross, either
    /// way round, and what stayed is not brought back where it was deleted.
    #[test]
    fn one_campus_with_deletes_local_is_enough() {
        // Deleted where they travel; kept where they stay local.
        let (_la, _lb, _p, a, b, [_w, o, top]) = pair("local-far", [false, true]);
        a.ix.lock_ok().delete(&o, "x").unwrap();
        both(&a, &b);
        assert!(b.ix.lock_ok().get(&o).is_some());
        assert!(b.ix.lock_ok().sets[&top].items.contains(&o));
        assert_eq!(b.sync.gone_at(&o).expect("told")[0]["name"], "North");
        b.ix.lock_ok().items.get_mut(&o).unwrap().title = "Kept".into();
        both(&a, &b);
        assert!(a.ix.lock_ok().get(&o).is_none(), "not back");
        assert!(b.sync.item_state(&o).is_none());

        // Deleted where they stay local; kept where they travel.
        let (_la, _lb, _p, a, b, [_w, o, _top]) = pair("local-near", [true, false]);
        a.ix.lock_ok().delete(&o, "x").unwrap();
        both(&a, &b);
        assert!(b.ix.lock_ok().get(&o).is_some() && b.ix.lock_ok().trash().is_empty());
        // A delete where they travel still reaches a campus that has the item.
        let (_la, _lb, _p, a, b, [w, _o, _top]) = pair("travel", [false, false]);
        a.ix.lock_ok().delete(&w, "x").unwrap();
        both(&a, &b);
        assert!(b.ix.lock_ok().get(&w).is_none());
    }

    /// A set under the synced one, and an entry, deleted at one campus stay at the
    /// other; taken again, they are as the other has them now.
    #[test]
    fn a_deleted_set_and_entry_stay_elsewhere_and_can_be_taken_again() {
        let (_la, _lb, _p, a, b, [w, o, top]) = pair("local-set", [true, true]);
        let child = index::new_id();
        {
            let mut ix = a.ix.lock_ok();
            ix.sets.insert(
                child.clone(),
                Set {
                    id: child.clone(),
                    name: "Songs".into(),
                    parent: Some(top.clone()),
                    items: vec![o.clone()],
                    ..Default::default()
                },
            );
            let s = ix.sets.get_mut(&top).unwrap();
            s.children.push(child.clone());
            s.entries.insert(
                E1.into(),
                index::SetEntry {
                    id: E1.into(),
                    kind: "presentation".into(),
                    name: "Welcome".into(),
                    rev: 1,
                    ..Default::default()
                },
            );
            s.layout = [(String::new(), vec![w.clone(), E1.to_owned(), o.clone()])].into();
            s.layout_at = 100;
            s.settle();
        }
        both(&a, &b);
        assert_eq!(b.ix.lock_ok().sets[&child].name, "Songs");
        assert!(b.ix.lock_ok().sets[&top].entries.contains_key(E1));

        // Deleted at one campus: both stay at the other.
        {
            let mut ix = a.ix.lock_ok();
            ix.sets.remove(&child);
            let s = ix.sets.get_mut(&top).unwrap();
            s.children.clear();
            s.entries.remove(E1);
            for l in s.layout.values_mut() {
                l.retain(|x| x != E1);
            }
            s.rev += 1;
        }
        both(&a, &b);
        {
            let ix = b.ix.lock_ok();
            assert_eq!(ix.sets[&child].items, vec![o.clone()]);
            assert_eq!(ix.sets[&top].children, vec![child.clone()]);
            assert_eq!(
                ix.sets[&top].layout[""],
                [w.clone(), E1.to_owned(), o.clone()]
            );
        }
        assert!(b.sync.gone_at(&child).is_some() && b.sync.gone_at(E1).is_some());
        assert_eq!(a.sync.left(&top).unwrap().len(), 2);

        // Changed where they stayed: nothing comes back where they were deleted.
        {
            let mut ix = b.ix.lock_ok();
            ix.sets.get_mut(&child).unwrap().name = "Hymns".into();
            let s = ix.sets.get_mut(&top).unwrap();
            let e = s.entries.get_mut(E1).unwrap();
            e.name = "Welcome all".into();
            e.rev += 1;
        }
        both(&a, &b);
        {
            let ix = a.ix.lock_ok();
            assert!(!ix.sets.contains_key(&child));
            assert!(ix.sets[&top].entries.is_empty() && ix.sets[&top].children.is_empty());
        }
        assert_eq!(b.ix.lock_ok().sets[&top].entries[E1].name, "Welcome all");

        // Taken again: as the other campus has them now.
        let n = a
            .sync
            .rejoin(&mut a.ix.lock_ok(), &top, &[child.clone(), E1.to_owned()])
            .unwrap();
        assert_eq!(n, 2);
        {
            let ix = a.ix.lock_ok();
            assert_eq!(ix.sets[&child].name, "Hymns");
            assert_eq!(ix.sets[&top].children, vec![child.clone()]);
            assert_eq!(ix.sets[&top].entries[E1].name, "Welcome all");
            assert_eq!(
                ix.sets[&top].layout[""],
                [w.clone(), E1.to_owned(), o.clone()]
            );
        }
        both(&a, &b);
        assert!(a.sync.left(&top).unwrap().is_empty());
        assert!(b.sync.gone_at(&child).is_none() && b.sync.gone_at(E1).is_none());
        assert!(b.ix.lock_ok().sets[&top].entries[E1].conflict_of.is_none());
        assert_eq!(b.ix.lock_ok().sets[&top].entries.len(), 1);
    }

    /// A set under the synced one left out at a campus: nothing of it is sent or taken;
    /// taken along again, it comes with what was made meanwhile.
    #[test]
    fn a_set_left_out_is_neither_sent_nor_taken() {
        let (la, _lb, _p, a, b, [_w, _o, top]) = pair("out", [true, true]);
        std::fs::write(la.join("Song.mp4"), b"song").unwrap();
        a.look();
        let child = index::new_id();
        let song = {
            let mut ix = a.ix.lock_ok();
            let song = id_of(&ix, "Song.mp4");
            ix.sets.insert(
                child.clone(),
                Set {
                    id: child.clone(),
                    name: "Playlists".into(),
                    parent: Some(top.clone()),
                    items: vec![song.clone()],
                    ..Default::default()
                },
            );
            ix.sets.get_mut(&top).unwrap().children.push(child.clone());
            song
        };
        a.sync.child(&mut a.ix.lock_ok(), &child, false).unwrap();
        assert!(a.sync.child(&mut a.ix.lock_ok(), &top, false).is_err());
        both(&a, &b);
        {
            let ix = b.ix.lock_ok();
            assert!(!ix.sets.contains_key(&child) && ix.get(&song).is_none());
            assert!(ix.sets[&top].children.is_empty());
        }
        assert_eq!(a.sync.status()["sets"][0]["out"], json!([child]));
        assert_eq!(a.ix.lock_ok().sets[&top].children, vec![child.clone()]);

        // Taken along again: it comes, with its item.
        a.sync.child(&mut a.ix.lock_ok(), &child, true).unwrap();
        both(&a, &b);
        {
            let ix = b.ix.lock_ok();
            assert_eq!(ix.sets[&child].items, vec![song.clone()]);
            assert!(ix.get(&song).is_some());
        }

        // Left out at the other campus now: what either changes stays where it is made.
        b.sync.child(&mut b.ix.lock_ok(), &child, false).unwrap();
        a.ix.lock_ok().sets.get_mut(&child).unwrap().name = "Lists".into();
        b.ix.lock_ok().sets.get_mut(&child).unwrap().items.clear();
        both(&a, &b);
        assert_eq!(b.ix.lock_ok().sets[&child].name, "Playlists");
        assert_eq!(a.ix.lock_ok().sets[&child].items, vec![song.clone()]);
        assert!(a.ix.lock_ok().get(&song).is_some());
        // With it again: the name holds at both; the item taken out of the set there
        // (deletes staying local) is out there only.
        b.sync.child(&mut b.ix.lock_ok(), &child, true).unwrap();
        both(&a, &b);
        for c in [&a, &b] {
            assert_eq!(c.ix.lock_ok().sets[&child].name, "Lists");
        }
        assert!(b.ix.lock_ok().sets[&child].items.is_empty());
        assert_eq!(a.ix.lock_ok().sets[&child].items, vec![song.clone()]);
        assert_eq!(b.sync.left(&top).unwrap()[0]["what"], "set_item");
    }

    /// Bytes that were only at the campus that deleted the item: said plainly, not as a
    /// failure.
    #[test]
    fn bytes_only_at_the_campus_that_deleted_are_unavailable() {
        let (la, lb, place) = (dir("unav-a"), dir("unav-b"), dir("unav-place"));
        std::fs::write(la.join("Big.mp4"), b"a big file").unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        let (big, top) = {
            let mut ix = a.ix.lock_ok();
            let big = id_of(&ix, "Big.mp4");
            let top = make_set(&mut ix, "Easter", &[&big]);
            // (Over the size limit: only its entry travels by itself.)
            ix.set_sync_max_mb(1).unwrap();
            ix.items.get_mut(&big).unwrap().size = 5 << 20;
            (big, top)
        };
        for c in [&a, &b] {
            c.sync
                .link(&c.ix.lock_ok(), &top, Some(Mode::Both))
                .unwrap();
        }
        a.sync.step(&a.ix, &|_| {}).unwrap();
        b.sync.step(&b.ix, &|_| {}).unwrap();
        assert!(b.ix.lock_ok().get(&big).is_some_and(|e| e.away));
        a.ix.lock_ok().delete(&big, "x").unwrap();
        a.sync.step(&a.ix, &|_| {}).unwrap();
        b.sync.step(&b.ix, &|_| {}).unwrap();
        let ix = b.ix.lock_ok();
        let e = ix.get(&big).expect("still listed");
        assert!(b.sync.unavailable(&big, e.sha256.as_deref().unwrap()));
        assert_ne!(
            b.sync.item_state(&big).map(|s| s["state"].clone()),
            Some(json!("failed"))
        );
    }

    /// A large set's change goes as what changed, a small record, and makes the same
    /// set at the other campus; a campus that no longer has the state the change was
    /// made from asks for the set whole and gets it.
    #[test]
    fn earlier_states_of_a_large_set_are_kept_as_what_differs() {
        let state = |n: usize, name: &str| {
            let entries: Map<String, Value> = (0..n)
                .map(|i| {
                    (
                        format!("{i:04}"),
                        json!({"name": format!("Song {i}"), "rev": 1}),
                    )
                })
                .collect();
            let order: Vec<String> = entries.keys().cloned().collect();
            json!({"name": name, "items": [], "entries": entries, "layout": {"": order},
                "layout_at": 5})
        };
        let mut l = Link::default();
        let (old, mid, now) = (state(300, "Old"), state(301, "Mid"), state(302, "Now"));
        let small = [state(3, "A"), state(4, "B")];
        l.sets.insert("big".into(), now.clone());
        l.hist.insert("big".into(), [old, mid, now.clone()].into());
        l.sets.insert("small".into(), small[1].clone());
        l.hist.insert("small".into(), small.clone().into());
        // (One never agreed: whole.)
        l.hist.insert("alone".into(), [state(300, "Alone")].into());
        let mut st = State::default();
        st.links.insert("big".into(), l);
        let v = st.to_json();
        let kept = &v["links"]["big"]["hist"];
        assert_eq!(kept["big"][2], json!({HIST_AS_CHANGE: true}));
        assert!(encode(&kept["big"]).len() < encode(&now).len() / 2);
        assert_eq!(kept["small"][0], small[0]);
        assert_eq!(kept["alone"][0]["name"], "Alone");
        let back =
            State::from_json(&serde_json::from_slice(&serde_json::to_vec(&v).unwrap()).unwrap());
        assert_eq!(back.links["big"].hist, st.links["big"].hist);
        assert_eq!(back.links["big"].sets, st.links["big"].sets);
        // (A file of before, the states whole: read as they are.)
        let mut before = v.clone();
        before["links"]["big"]["hist"] = json!(st.links["big"].hist);
        assert_eq!(
            State::from_json(&before).links["big"].hist,
            st.links["big"].hist
        );
    }

    #[test]
    fn a_large_set_as_agreed_is_not_looked_through_again() {
        let (la, lb, place) = (dir("same-a"), dir("same-b"), dir("same-place"));
        std::fs::write(la.join("Loop.mp4"), b"loop").unwrap();
        let ca = Campus::new(&la, "North", &place);
        let cb = Campus::new(&lb, "South", &place);
        let top = {
            let mut ix = ca.ix.lock_ok();
            let l = id_of(&ix, "Loop.mp4");
            let top = make_set(&mut ix, "Sunday", &[&l]);
            let s = ix.sets.get_mut(&top).unwrap();
            let mut order = vec![l];
            for i in 0..SAME_FROM {
                let id = format!("{i:016x}");
                s.entries.insert(
                    id.clone(),
                    index::SetEntry {
                        id: id.clone(),
                        kind: "song".into(),
                        name: format!("Song {i}"),
                        rev: 1,
                        ..Default::default()
                    },
                );
                order.push(id);
            }
            s.layout = [(String::new(), order)].into();
            s.layout_at = 100;
            s.settle();
            top
        };
        for c in [&ca, &cb] {
            c.sync
                .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(true))
                .unwrap();
        }
        both(&ca, &cb);
        both(&ca, &cb);
        let known = |c: &Campus| {
            let st = c.sync.state.lock_ok();
            let l = &st.links[&top];
            l.same.borrow().get(&top).is_some_and(|(t, _)| *t == l.turn)
        };
        assert!(known(&ca) && known(&cb));
        // A change here is still sent; one taken in is not sent back, and a change
        // made after it goes.
        let one = format!("{:016x}", 7);
        let rename = |c: &Campus, to: &str| {
            let mut ix = c.ix.lock_ok();
            let e = ix
                .sets
                .get_mut(&top)
                .unwrap()
                .entries
                .get_mut(&one)
                .unwrap();
            e.name = to.into();
            e.rev += 1;
        };
        rename(&ca, "First");
        both(&ca, &cb);
        assert_eq!(cb.ix.lock_ok().sets[&top].entries[&one].name, "First");
        both(&ca, &cb);
        assert!(known(&ca) && known(&cb));
        rename(&cb, "Second");
        both(&ca, &cb);
        assert_eq!(ca.ix.lock_ok().sets[&top].entries[&one].name, "Second");
        // An entry deleted here, deletes staying local: said once, kept there.
        let two = format!("{:016x}", 9);
        {
            let mut ix = ca.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            s.entries.remove(&two);
            s.settle();
        }
        both(&ca, &cb);
        both(&ca, &cb);
        assert!(known(&ca) && known(&cb));
        assert!(cb.ix.lock_ok().sets[&top].entries.contains_key(&two));
        assert!(!ca.ix.lock_ok().sets[&top].entries.contains_key(&two));
        // Taken again: back here.
        ca.sync
            .rejoin(&mut ca.ix.lock_ok(), &top, std::slice::from_ref(&two))
            .unwrap();
        both(&ca, &cb);
        both(&ca, &cb);
        assert!(ca.ix.lock_ok().sets[&top].entries.contains_key(&two));
    }

    #[test]
    fn a_large_sets_change_goes_as_what_changed() {
        // (What changed, and back.)
        let a = json!({"name": "A", "items": ["x"], "entries": {"1": {"n": 1}, "2": {"n": 2}},
            "layout": {"": ["1", "2"]}, "old": true});
        let b = json!({"name": "B", "items": ["x"], "entries": {"2": {"n": 3}, "3": {"n": 4}},
            "layout": {"": ["2", "3"], "f": []}});
        assert_eq!(changed(&a, &changes(&a, &b)), b);
        assert_eq!(changed(&b, &changes(&b, &a)), a);
        assert_eq!(changes(&a, &a)["top"], json!({}));

        let (la, lb, place) = (dir("delta-a"), dir("delta-b"), dir("delta-place"));
        std::fs::write(la.join("Loop.mp4"), b"loop").unwrap();
        let ca = Campus::new(&la, "North", &place);
        let cb = Campus::new(&lb, "South", &place);
        let top = {
            let mut ix = ca.ix.lock_ok();
            let l = id_of(&ix, "Loop.mp4");
            let top = make_set(&mut ix, "Sunday", &[&l]);
            let s = ix.sets.get_mut(&top).unwrap();
            let mut order = vec![l];
            for i in 0..600 {
                let id = format!("{i:016x}");
                s.entries.insert(
                    id.clone(),
                    index::SetEntry {
                        id: id.clone(),
                        kind: "song".into(),
                        name: format!("Song {i}"),
                        rev: 1,
                        ..Default::default()
                    },
                );
                order.push(id);
            }
            s.layout = [(String::new(), order)].into();
            s.layout_at = 100;
            s.settle();
            top
        };
        for c in [&ca, &cb] {
            c.sync
                .link_with(&c.ix.lock_ok(), &top, Some(Mode::Both), Some(true))
                .unwrap();
        }
        both(&ca, &cb);
        assert_eq!(cb.ix.lock_ok().sets[&top].entries.len(), 600);
        let in_place = || -> u64 {
            let d = place.join(&top).join("c");
            let mut n = 0;
            for c in std::fs::read_dir(&d).unwrap().flatten() {
                for f in std::fs::read_dir(c.path()).unwrap().flatten() {
                    n += f.metadata().unwrap().len();
                }
            }
            n
        };
        let before = in_place();
        assert!(before > WHOLE_UNDER as u64, "{before}");
        let one = format!("{:016x}", 7);
        let rename = |c: &Campus, to: &str| {
            let mut ix = c.ix.lock_ok();
            let e = ix
                .sets
                .get_mut(&top)
                .unwrap()
                .entries
                .get_mut(&one)
                .unwrap();
            e.name = to.into();
            e.rev += 1;
        };
        rename(&ca, "Changed");
        both(&ca, &cb);
        assert_eq!(cb.ix.lock_ok().sets[&top].entries[&one].name, "Changed");
        let sent = in_place() - before;
        assert!(sent < 2000, "{sent} bytes for one entry's change");
        // A change made from a state the other campus doesn't keep: the set is asked
        // for whole, and taken.
        {
            let mut st = ca.sync.state.lock_ok();
            let l = st.links.get_mut(&top).unwrap();
            l.sets.get_mut(&top).unwrap()["entries"][format!("{:016x}", 8)]["name"] =
                json!("Never agreed");
        }
        rename(&ca, "Changed again");
        both(&ca, &cb);
        both(&ca, &cb);
        assert_eq!(
            cb.ix.lock_ok().sets[&top].entries[&one].name,
            "Changed again"
        );
        assert!(cb.sync.state.lock_ok().links[&top].need.is_empty());
        assert_eq!(cb.ix.lock_ok().sets[&top].entries.len(), 600);
        // And on as before.
        rename(&ca, "Third");
        both(&ca, &cb);
        assert_eq!(cb.ix.lock_ok().sets[&top].entries[&one].name, "Third");
    }

    /// A record larger than a batch goes as parts and is the same record where it is
    /// read; batches count as read only once the record is whole, and one never
    /// finished is passed over when another record follows.
    #[test]
    fn a_record_larger_than_a_batch_goes_in_parts() {
        let big = json!({"t": "set", "id": "S1", "set": {"text": "x".repeat(3 * BATCH_BYTES)}});
        let small = json!({"t": "item", "id": "A"});
        let out = batches(&[small.clone(), big.clone(), small.clone()]);
        assert!(out.len() >= 4, "{}", out.len());
        for b in &out {
            assert!(encode(&Value::from(b.clone())).len() <= BATCH_BYTES + 4096);
        }
        // Read all at once.
        let mut w = Whole::default();
        let all: Vec<bool> = out.iter().map(|b| w.batch(b.clone())).collect();
        assert_eq!(all.last(), Some(&true));
        assert!(all.contains(&false));
        assert_eq!(w.recs, [small.clone(), big.clone(), small.clone()]);
        // Read when only the first batches are in the place: nothing of the big one,
        // and the batches it began in don't count as read.
        let mut w = Whole::default();
        let read: Vec<bool> = out[..2].iter().map(|b| w.batch(b.clone())).collect();
        assert_eq!(read.last(), Some(&false));
        assert!(w.recs.iter().all(|r| r["t"] != "set"));
        // One never finished, another record after it: passed over.
        let mut w = Whole::default();
        w.batch(out[1].clone());
        assert!(w.batch(vec![small.clone()]));
        assert_eq!(w.recs.back(), Some(&small));
        assert!(w.recs.iter().all(|r| r["t"] != "set" && r["t"] != "part"));
    }

    /// Figures for the docs: one set at its limits (as many entries as a set holds, as
    /// many folders, two levels deep) through the sets' requests, the index's saving and
    /// the sync. Each figure on a line of its own, starting `figures:`; run by hand with
    /// the output shown. The set is put together in memory (one request an entry would
    /// save the index after each); its last few entries are made by request, to time a
    /// make at the limit.
    #[test]
    #[ignore = "measures; run by hand"]
    fn figures_at_the_set_limits() {
        use crate::kinds;
        use crate::server::{Caller, LibraryServer};
        use std::time::Instant;

        const ENTRIES: usize = 50_000;
        const FOLDERS: usize = 2_000;
        // 40 folders at the set's top, 49 in each of them: 2,000; 25 entries in each.
        const FOLDERS_TOP: usize = 40;
        const FOLDERS_UNDER: usize = 49;
        const PER_FOLDER: usize = 25;
        // The entries made by request at the end, one each in the last folders.
        const BY_REQUEST: usize = 10;
        const FOLDER_IDS: u64 = 0xf0f0_0000_0000_0000;
        const ENTRY_IDS: u64 = 0xe0e0_0000_0000_0000;
        const KINDS: [&str; 3] = ["presentation", "playlist", "media-cue"];

        /// The process's resident memory (kB), where the system says it.
        fn rss_kb() -> Option<u64> {
            if !cfg!(target_os = "linux") {
                return None;
            }
            let s = std::fs::read_to_string("/proc/self/status").ok()?;
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|r| r.trim().trim_end_matches("kB").trim().parse().ok())
        }
        fn rss(at: &str) {
            match rss_kb() {
                Some(k) => eprintln!(
                    "figures: resident memory {at}: {:.1} MiB",
                    k as f64 / 1024.0
                ),
                None => eprintln!("figures: resident memory {at}: not known on this system"),
            }
        }
        fn ms(d: Duration) -> f64 {
            d.as_secs_f64() * 1000.0
        }
        /// The median, the shortest and the longest of `v`, in ms.
        fn spread(mut v: Vec<Duration>) -> (f64, f64, f64) {
            v.sort();
            (ms(v[v.len() / 2]), ms(v[0]), ms(v[v.len() - 1]))
        }
        /// The bytes of every file under `p`.
        fn bytes_in(p: &Path) -> u64 {
            std::fs::read_dir(p)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| {
                    let t = e.file_type().unwrap();
                    if t.is_dir() {
                        bytes_in(&e.path())
                    } else {
                        e.metadata().map_or(0, |m| m.len())
                    }
                })
                .sum()
        }
        /// Each file in the library's own folder, with its size.
        fn files_in(p: &Path) -> String {
            let mut out: Vec<String> = std::fs::read_dir(p)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| {
                    let n = e.metadata().map_or(0, |m| m.len());
                    format!("{} {n} bytes", e.file_name().to_string_lossy())
                })
                .collect();
            out.sort();
            out.join(", ")
        }
        let entry_id = |n: usize| format!("{:016x}", ENTRY_IDS + n as u64);

        eprintln!(
            "figures: a {} build",
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
        );
        let base = dir("figures");
        let lib_dir = base.join("library");
        std::fs::create_dir_all(&lib_dir).unwrap();
        let lib = LibraryServer::open(&lib_dir, "Figures").unwrap();
        let op = Caller {
            machine: String::new(),
            user: "op".into(),
            role: "operator".into(),
        };
        let ask = |kind: &str, v: Value| {
            crate::sets::request(&lib, &op, kind, &v).expect("a sets request")
        };
        let sid = ask(kinds::SET_MAKE, json!({"name": "At the limits"})).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        rss("before the set");

        // The set put together in memory: its folders, its entries (opaque: a kind, a
        // name and a little data), its layout, settled once.
        let started = Instant::now();
        let short: Vec<String> = {
            let mut ix = lib.index.lock_ok();
            let s = ix.sets.get_mut(&sid).unwrap();
            let mut layout: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let mut lists: Vec<String> = Vec::new();
            for t in 0..FOLDERS_TOP {
                let top = format!("{:016x}", FOLDER_IDS + (t * 100) as u64);
                s.folders.insert(
                    top.clone(),
                    index::SetFolder {
                        id: top.clone(),
                        name: format!("Part {}", t + 1),
                        ..Default::default()
                    },
                );
                layout.entry(String::new()).or_default().push(top.clone());
                lists.push(top.clone());
                for u in 0..FOLDERS_UNDER {
                    let f = format!("{:016x}", FOLDER_IDS + (t * 100 + u + 1) as u64);
                    s.folders.insert(
                        f.clone(),
                        index::SetFolder {
                            id: f.clone(),
                            name: format!("Part {}.{}", t + 1, u + 1),
                            parent: Some(top.clone()),
                            ..Default::default()
                        },
                    );
                    layout.entry(top.clone()).or_default().push(f.clone());
                    lists.push(f);
                }
            }
            let short = lists[lists.len() - BY_REQUEST..].to_vec();
            let mut n = 0;
            for f in &lists {
                let here = if short.contains(f) {
                    PER_FOLDER - 1
                } else {
                    PER_FOLDER
                };
                for _ in 0..here {
                    let id = entry_id(n);
                    s.entries.insert(
                        id.clone(),
                        index::SetEntry {
                            id: id.clone(),
                            kind: KINDS[n % KINDS.len()].into(),
                            name: format!("Entry {}", n + 1),
                            data: Some(json!({"slides": n % 40, "look": "plain"})),
                            rev: 1,
                            ..Default::default()
                        },
                    );
                    layout.entry(f.clone()).or_default().push(id);
                    n += 1;
                }
            }
            s.layout = layout;
            s.layout_at = idn_common::epoch::millis();
            s.settle();
            s.rev += 1;
            short
        };
        eprintln!(
            "figures: the set put together in memory (not a figure): {:.1} ms",
            ms(started.elapsed())
        );
        rss("after the set, before the first save");
        {
            let ix = lib.index.lock_ok();
            let t = Instant::now();
            lib.saved(&ix);
            eprintln!(
                "figures: the first save after it (as the server saves): {:.1} ms",
                ms(t.elapsed())
            );
            let t = Instant::now();
            ix.save_whole().unwrap();
            eprintln!(
                "figures: the whole index serialized and written once: {:.1} ms",
                ms(t.elapsed())
            );
        }
        let meta = lib_dir.join(META_DIR);
        eprintln!(
            "figures: the saved index on disk ({}): {} bytes",
            index::INDEX_FILE,
            std::fs::metadata(meta.join(index::INDEX_FILE)).map_or(0, |m| m.len())
        );
        rss("after the set, saved");

        // The last entries made by request, at the limit (the index saved after each).
        let mut times = Vec::new();
        for f in &short {
            let t = Instant::now();
            ask(
                kinds::SET_ENTRY_MAKE,
                json!({"set": sid, "kind": "presentation", "name": "Made by request",
                    "folder": f}),
            )
            .unwrap();
            times.push(t.elapsed());
        }
        let (m, lo, hi) = spread(times);
        eprintln!(
            "figures: set_entry_make by request at the limit, index saved: median {m:.1} ms \
             (shortest {lo:.1}, longest {hi:.1}; {BY_REQUEST} calls)"
        );
        let more = ask(
            kinds::SET_ENTRY_MAKE,
            json!({"set": sid, "kind": "presentation", "name": "One too many"}),
        );
        eprintln!(
            "figures: one more entry refused: {}",
            more.err().unwrap_or_else(|| "NOT refused".into())
        );
        let brief = ask(kinds::SETS, json!({"id": sid, "brief": true})).unwrap();
        assert_eq!(brief["counts"]["entries"], ENTRIES);
        assert_eq!(brief["counts"]["folders"], FOLDERS);

        // `set_entries {ids}`: as many ids as one call may ask for, spread over the set.
        let ids: Vec<String> = (0..index::MAX_SET_ENTRIES_ASKED)
            .map(|k| entry_id(k * 49))
            .collect();
        // (Once first, not timed.)
        let mut answer = ask(kinds::SET_ENTRIES, json!({ "ids": ids })).unwrap();
        let mut times = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            answer = ask(kinds::SET_ENTRIES, json!({ "ids": ids })).unwrap();
            times.push(t.elapsed());
        }
        let (m, lo, hi) = spread(times);
        eprintln!(
            "figures: set_entries for {} ids: median {m:.1} ms (shortest {lo:.1}, longest \
             {hi:.1}; 20 calls); {} entries answered, {} bytes",
            ids.len(),
            answer["entries"].as_array().map_or(0, Vec::len),
            answer.to_string().len()
        );

        // `set_entries {set}`: every entry of the set in layout order.
        let mut times = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            answer = ask(kinds::SET_ENTRIES, json!({ "set": sid })).unwrap();
            times.push(t.elapsed());
        }
        let (m, _, hi) = spread(times);
        eprintln!(
            "figures: set_entries for the whole set: median {m:.1} ms (longest {hi:.1}; 5 \
             calls); {} entries, {} bytes",
            answer["entries"].as_array().map_or(0, Vec::len),
            answer.to_string().len()
        );

        // The set's full answer.
        let mut times = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            answer = ask(kinds::SETS, json!({ "id": sid })).unwrap();
            times.push(t.elapsed());
        }
        let (m, _, hi) = spread(times);
        eprintln!(
            "figures: the set's full answer (sets {{id}}): median {m:.1} ms (longest {hi:.1}; \
             5 calls); {} bytes as JSON",
            answer.to_string().len()
        );

        // The brief listing of the library's sets.
        let mut times = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            answer = ask(kinds::SETS, json!({ "brief": true })).unwrap();
            times.push(t.elapsed());
        }
        let (m, lo, hi) = spread(times);
        eprintln!(
            "figures: sets {{brief}} over the library: median {m:.2} ms (shortest {lo:.2}, \
             longest {hi:.2}; 20 calls); {} bytes",
            answer.to_string().len()
        );

        // One entry changed by request: the change and the index saved as the server
        // saves it.
        let mut times = Vec::new();
        for k in 0..50 {
            let id = entry_id((k * 997) % (ENTRIES - BY_REQUEST));
            let t = Instant::now();
            ask(
                kinds::SET_ENTRY_CHANGE,
                json!({"set": sid, "id": id, "name": format!("Renamed {k}")}),
            )
            .unwrap();
            times.push(t.elapsed());
        }
        let (m, lo, hi) = spread(times);
        eprintln!(
            "figures: set_entry_change by request, index saved: median {m:.1} ms (shortest \
             {lo:.1}, longest {hi:.1}; 50 calls)"
        );
        eprintln!(
            "figures: the library's own files after them: {}",
            files_in(&meta)
        );

        // The same apart: the change in memory alone, then the save alone.
        let (mut changes, mut saves) = (Vec::new(), Vec::new());
        for k in 0..50 {
            let id = entry_id((k * 991 + 7) % (ENTRIES - BY_REQUEST));
            let mut held = lib.index.lock_ok();
            let ix = &mut *held;
            let t = Instant::now();
            ix.set_entry_change_with(
                &op,
                &json!({"set": sid, "id": id, "name": format!("Changed {k}")}),
                false,
            )
            .unwrap();
            changes.push(t.elapsed());
            if k < 10 {
                let t = Instant::now();
                lib.saved(ix);
                saves.push(t.elapsed());
            }
        }
        lib.saved(&lib.index.lock_ok());
        let (m, lo, hi) = spread(changes);
        eprintln!(
            "figures: set_entry_change in memory alone: median {m:.2} ms (shortest {lo:.2}, \
             longest {hi:.2}; 50 changes)"
        );
        let (m, lo, hi) = spread(saves);
        eprintln!(
            "figures: the save after one change alone: median {m:.1} ms (shortest {lo:.1}, \
             longest {hi:.1}; 10 saves; a journal record or the whole index by turns)"
        );
        let set = lib.index.lock_ok().sets[&sid].clone();
        lib.close().unwrap();

        // The sync between two campuses: the set at one, nothing at the other.
        let (la, lb, place) = (base.join("north"), base.join("south"), base.join("place"));
        for d in [&la, &lb] {
            std::fs::create_dir_all(d.join(META_DIR)).unwrap();
        }
        std::fs::create_dir_all(&place).unwrap();
        let a = Campus::new(&la, "North", &place);
        let b = Campus::new(&lb, "South", &place);
        {
            let mut ix = a.ix.lock_ok();
            ix.sets.insert(sid.clone(), set);
            ix.top_sets.push(sid.clone());
        }
        for c in [&a, &b] {
            c.sync
                .link_with(&c.ix.lock_ok(), &sid, Some(Mode::Both), Some(false))
                .unwrap();
        }
        let record = encode(&json!({"k": "set", "id": sid, "was": null,
            "now": set_json(&a.ix.lock_ok().sets[&sid])}))
        .len();
        eprintln!(
            "figures: the set's sync record: {record} bytes, about {} an entry (one batch \
             holds at most {BATCH_BYTES}; a larger record goes in parts)",
            record / ENTRIES
        );
        let pass = |what: &str| {
            let t = Instant::now();
            a.sync.step(&a.ix, &|_| {}).unwrap();
            let sent = t.elapsed();
            let t = Instant::now();
            b.sync.step(&b.ix, &|_| {}).unwrap();
            let took = t.elapsed();
            let there = match b.ix.lock_ok().sets.get(&sid) {
                Some(s) => format!("the set with {} entries", s.entries.len()),
                None => "no such set".into(),
            };
            eprintln!(
                "figures: sync, {what}: sending campus {:.1} ms, taking campus {:.1} ms; the \
                 place holds {} bytes; the other campus has {there}",
                ms(sent),
                ms(took),
                bytes_in(&place)
            );
        };
        pass("first pass");
        let first = entry_id(0);
        a.ix.lock_ok()
            .set_entry_change_with(
                &op,
                &json!({"set": sid, "id": first, "name": "Changed for the sync"}),
                false,
            )
            .unwrap();
        pass("after one entry changed");
        let name =
            b.ix.lock_ok()
                .sets
                .get(&sid)
                .and_then(|s| s.entries.get(&first))
                .map(|e| e.name.clone());
        eprintln!("figures: sync, the changed entry at the other campus: {name:?}");
        eprintln!(
            "figures: sync, the sending campus's own state file: {} bytes",
            std::fs::metadata(la.join(META_DIR).join(STATE_FILE)).map_or(0, |m| m.len())
        );
        rss("at the end");
    }

    /// The same change made to an entry at two campuses, at two times, is one change, at
    /// the later time; two changes each its own way are kept twice, each with its own
    /// time, the second's id made of its content only. An entry kept before times were
    /// has none, and loads.
    #[test]
    fn an_entry_says_when_it_changed() {
        let timed = |name: &str, at: u64| {
            let mut e = entry(E1, name);
            e["changed"] = json!(at);
            e
        };
        let set = |e: Value| rich(&[e], &[], json!({"": [E1, M1]}), 10);
        let base = set(timed("One", 100));
        // The same change at both, at two times: one entry, the later time, no second.
        let (mine, theirs) = (set(timed("One again", 300)), set(timed("One again", 200)));
        for (m, t) in [(&mine, &theirs), (&theirs, &mine)] {
            let (got, seconds) = merge_entries(&base, m, t);
            assert!(seconds.is_empty(), "{got:?}");
            assert_eq!(got.len(), 1);
            assert_eq!(got[E1]["changed"], 300);
            assert_eq!(got[E1]["name"], "One again");
        }
        // Each its own way: kept twice, each with its own time; the second's id the
        // same as for the same content without a time.
        let (mine, theirs) = (set(timed("North's", 300)), set(timed("South's", 200)));
        let (got, seconds) = merge_entries(&base, &mine, &theirs);
        assert_eq!(seconds.len(), 1);
        let (second, first) = &seconds[0];
        assert_eq!(first, E1);
        assert_eq!(
            (&got[E1]["name"], &got[E1]["changed"]),
            (&json!("South's"), &json!(200))
        );
        assert_eq!(
            (&got[second]["name"], &got[second]["changed"]),
            (&json!("North's"), &json!(300))
        );
        let (_, plain) = merge_entries(&base, &set(entry(E1, "North's")), &theirs);
        assert_eq!(&plain[0].0, second);
        // Kept before times were: none, and loads.
        let old = index::SetEntry::from_json(&entry(E1, "One")).unwrap();
        assert_eq!(old.changed, 0);
        assert!(old.to_json().get("changed").is_none());
    }

    /// Through two campuses: an entry changed the same way at both is one change at
    /// both, at the later of the two times; changed each its own way, it is kept twice
    /// at both, the second under the same id at both, each saying when it changed and
    /// the second when the campus whose change it holds made it.
    #[test]
    fn an_entry_changed_at_two_campuses_keeps_its_times() {
        use sha2::{Digest, Sha256};
        let (_la, _lb, _p, a, b, top) = folder_pair("entry-times", [true, true]);
        let who = crate::server::Caller::local(&json!({}));
        let change = |c: &Campus, name: &str, at: u64| {
            let mut ix = c.ix.lock_ok();
            let v = ix
                .set_entry_change_with(&who, &json!({"set": top, "id": E1, "name": name}), false)
                .unwrap();
            assert!(v["changed"].as_u64().is_some_and(|t| t > 0), "{v}");
            // (A known time, as that campus's clock said it.)
            let s = ix.sets.get_mut(&top).unwrap();
            s.entries.get_mut(E1).unwrap().changed = at;
        };
        change(&a, "Hello", 1_000);
        change(&b, "Hello", 2_000);
        both(&a, &b);
        for c in [&a, &b] {
            let ix = c.ix.lock_ok();
            let s = &ix.sets[&top];
            assert!(s.entries.values().all(|e| e.conflict_of.is_none()));
            let e = &s.entries[E1];
            assert_eq!((e.name.as_str(), e.changed), ("Hello", 2_000));
        }

        change(&a, "North's", 3_000);
        change(&b, "South's", 4_000);
        both(&a, &b);
        let campus = |c: &Campus| c.sync.state.lock_ok().campus.clone();
        let (hi, hi_name, hi_at, lo_name, lo_at) = if campus(&a) > campus(&b) {
            (campus(&a), "North's", 3_000, "South's", 4_000)
        } else {
            (campus(&b), "South's", 4_000, "North's", 3_000)
        };
        let mut ids = Vec::new();
        for c in [&a, &b] {
            let ix = c.ix.lock_ok();
            let s = &ix.sets[&top];
            let second = s
                .entries
                .values()
                .find(|e| e.conflict_of.as_deref() == Some(E1))
                .expect("kept twice");
            let first = ix.entry_json(&s.entries[E1]);
            let sj = ix.entry_json(second);
            assert_eq!(
                (&first["name"], &first["changed"]),
                (&json!(lo_name), &json!(lo_at))
            );
            assert!(first.get("conflict_by").is_none());
            assert_eq!(
                (&sj["name"], &sj["changed"]),
                (&json!(hi_name), &json!(hi_at))
            );
            assert_eq!(sj["conflict_by"]["campus"], hi.as_str());
            assert_eq!(sj["conflict_by"]["at"], hi_at);
            ids.push(second.id.clone());
        }
        assert_eq!(ids[0], ids[1]);
        // (Made of the content alone: the time is not in it.)
        let plain = json!({"id": E1, "kind": "song", "name": hi_name});
        let made = idn_common::hex::hex(
            &Sha256::digest(format!("{E1}{}", canonical(&plain)).as_bytes())[..8],
        );
        assert_eq!(ids[0], made);
    }

    /// A delete taken in from another campus is listed among what sync deleted here,
    /// with who made it, when, at which campus, and whether for every campus, through a
    /// restart; one kept here says who made it and why it is kept; one left at its own
    /// campus says who made it there, and that it was not for every campus.
    #[test]
    fn deletes_say_who_and_whether_for_every_campus() {
        // For every campus, deletes local at both: gone at the other, and listed there.
        let (_la, lb, _p, a, b, top) = folder_pair("deleted-ev", [true, true]);
        let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
        delete_folder(&a, &top, F1);
        remove_entry(&a, &top, E2);
        a.ix.lock_ok().delete(&l, "DESK (ann)").unwrap();
        a.sync.deleted_by(
            &[F1.to_owned(), E2.to_owned(), l.clone()],
            "DESK (ann)",
            true,
        );
        both(&a, &b);
        assert!(b.ix.lock_ok().get(&l).is_none());
        let d = b.sync.deleted_here(&top).unwrap();
        let find = |id: &str| {
            d.iter()
                .find(|x| x["id"] == id)
                .cloned()
                .unwrap_or_else(|| panic!("{id}: {d:?}"))
        };
        let north = a.sync.state.lock_ok().campus.clone();
        for (id, what) in [(F1, "folder"), (E2, "entry"), (l.as_str(), "item")] {
            let x = find(id);
            assert_eq!(
                (&x["what"], &x["by"], &x["everywhere"], &x["campus"]),
                (
                    &json!(what),
                    &json!("DESK (ann)"),
                    &json!(true),
                    &json!(north)
                ),
                "{x}"
            );
            assert!(x["at"].as_u64().is_some_and(|t| t > 0), "{x}");
        }
        assert_eq!(find(E2)["name"], "Songs");
        assert_eq!(find(F1)["name"], "First half");
        assert_eq!(find(l.as_str())["name"], "Loop.mp4");
        // Kept through a restart.
        assert_eq!(SetSync::open(&lb, "South").deleted_here(&top).unwrap(), d);
        // A thing no synced set holds: nothing kept to say.
        a.sync
            .deleted_by(&["0000000000000bad".to_owned()], "DESK (ann)", true);
        {
            let st = a.sync.state.lock_ok();
            let k = &st.links[&top];
            assert!(
                k.ev.is_empty() && k.del.is_empty(),
                "{:?} {:?}",
                k.ev,
                k.del
            );
        }

        // Deletes travelling at both, not for every campus: listed so at the other.
        let (_la, _lb, _p, a, b, top) = folder_pair("deleted-travel", [false, false]);
        remove_entry(&a, &top, E1);
        a.sync.deleted_by(&[E1.to_owned()], "DESK (bob)", false);
        both(&a, &b);
        assert!(!b.ix.lock_ok().sets[&top].entries.contains_key(E1));
        let d = b.sync.deleted_here(&top).unwrap();
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(
            (&d[0]["id"], &d[0]["what"], &d[0]["by"], &d[0]["everywhere"]),
            (
                &json!(E1),
                &json!("entry"),
                &json!("DESK (bob)"),
                &json!(false)
            )
        );

        // Local at both, not for every campus: left here, let go of there, with who.
        let (_la, _lb, _p, a, b, [_w, o, top]) = pair("deleted-let-go", [true, true]);
        a.ix.lock_ok().delete(&o, "DESK (dee)").unwrap();
        both(&a, &b);
        let left = a.sync.left(&top).unwrap();
        let trashed = a.ix.lock_ok().trash().into_iter().find(|t| t.entry.id == o);
        assert_eq!(
            (&left[0]["by"], &left[0]["everywhere"], &left[0]["at"]),
            (
                &json!("DESK (dee)"),
                &json!(false),
                &json!(trashed.unwrap().at * 1000)
            )
        );
        let g = b.sync.gone_at(&o).expect("told");
        assert_eq!(
            (&g[0]["by"], &g[0]["everywhere"], &g[0]["kept"]),
            (&json!("DESK (dee)"), &json!(false), &json!("let_go"))
        );
        assert!(b.sync.deleted_here(&top).unwrap().is_empty());

        // Travelling there, local here: kept here as deletes stay local.
        let (_la, _lb, _p, a, b, [_w, o, _top]) = pair("deleted-kept", [false, true]);
        a.ix.lock_ok().delete(&o, "DESK (cy)").unwrap();
        both(&a, &b);
        let g = b.sync.gone_at(&o).expect("told");
        assert_eq!(
            (&g[0]["by"], &g[0]["everywhere"], &g[0]["kept"]),
            (&json!("DESK (cy)"), &json!(false), &json!("local"))
        );

        // For every campus, refused here: kept, and said so.
        let (_la, _lb, _p, a, b, top) = folder_pair("deleted-refused", [true, true]);
        b.sync.take_everywhere(&top, false).unwrap();
        let l = id_of(&a.ix.lock_ok(), "Loop.mp4");
        a.ix.lock_ok().delete(&l, "DESK (eve)").unwrap();
        a.sync
            .deleted_by(std::slice::from_ref(&l), "DESK (eve)", true);
        both(&a, &b);
        let g = b.sync.gone_at(&l).expect("told");
        assert_eq!(
            (&g[0]["by"], &g[0]["everywhere"], &g[0]["kept"]),
            (&json!("DESK (eve)"), &json!(true), &json!("refused"))
        );
    }

    /// The state kept before who deleted a thing and why it is kept were: each campus's
    /// plain time loads, who and why not known; as kept now, all of it reads back.
    #[test]
    fn gone_kept_before_and_now_loads() {
        let top = "00000000000000aa";
        let mut links = Map::new();
        links.insert(
            top.to_owned(),
            json!({"mode": "both", "gone": {E1: {"c2": 123}}}),
        );
        let mut st = State::from_json(&json!({"campus": "c1", "name": "East", "links": links}));
        let l = st.links.get_mut(top).unwrap();
        assert_eq!(
            l.gone[E1]["c2"],
            Gone {
                at: 123,
                ..Gone::default()
            }
        );
        assert_eq!(
            l.gone_at(E1).unwrap()[0],
            json!({"campus": "c2", "name": null, "at": 123, "by": null, "everywhere": false,
                "kept": null})
        );
        assert!(l.del.is_empty() && l.deleted.is_empty());
        l.mark_gone(
            E2,
            "c2",
            Gone {
                at: 5,
                by: Some("DESK (ann)".into()),
                everywhere: true,
                kept: kept::REFUSED.into(),
            },
        );
        l.del
            .insert(E3.to_owned(), json!({"by": "DESK (ann)", "at": 7}));
        l.note_deleted(json!({"id": F1, "what": "folder", "name": "Music", "at": 9,
            "by": null, "campus": "c2", "everywhere": true}));
        let back = State::from_json(&st.to_json());
        let (was, now) = (&st.links[top], &back.links[top]);
        assert_eq!(was.gone, now.gone);
        assert_eq!(was.del, now.del);
        assert_eq!(was.deleted, now.deleted);
    }

    /// A place that runs its hook once, as the first file is written to it (a pass under
    /// way, sending what it worked out).
    struct HookPlace {
        inner: FolderPlace,
        hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl Place for HookPlace {
        fn put(&self, path: &str, data: &[u8]) -> io::Result<()> {
            let hook = self.hook.lock_ok().take();
            if let Some(h) = hook {
                h();
            }
            self.inner.put(path, data)
        }
        fn get(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
            self.inner.get(path)
        }
        fn list(&self, dir: &str) -> io::Result<Vec<String>> {
            self.inner.list(dir)
        }
        fn exists(&self, path: &str) -> io::Result<bool> {
            self.inner.exists(path)
        }
        fn upload(&self, local: &Path, path: &str) -> io::Result<()> {
            self.inner.upload(local, path)
        }
        fn download(&self, path: &str, local: &Path) -> io::Result<()> {
            self.inner.download(path, local)
        }
    }

    /// A delete for every campus made while a pass sends what it worked out before: its
    /// mark stays for the next pass, which sends it as a delete that travels (not as one
    /// let go of here only).
    #[test]
    fn a_delete_made_while_a_pass_sends_keeps_its_mark() {
        let (la, lb, place) = (dir("mark-a"), dir("mark-b"), dir("mark-place"));
        std::fs::write(la.join("Welcome.mp4"), b"welcome").unwrap();
        std::fs::write(la.join("Outro.mp4"), b"outro").unwrap();
        let mut ix = Index::open(&la);
        ix.rescan();
        hash_all(&mut ix);
        let (w, o) = (id_of(&ix, "Welcome.mp4"), id_of(&ix, "Outro.mp4"));
        let top = make_set(&mut ix, "Easter", &[&w, &o]);
        let ix = Arc::new(Mutex::new(ix));
        let sync = Arc::new(SetSync::open(&la, "North"));
        let hooked = Arc::new(HookPlace {
            inner: FolderPlace::new(&*place),
            hook: Mutex::new(None),
        });
        sync.set_place(Some(hooked.clone() as Arc<dyn Place>));
        let b = Campus::new(&lb, "South", &place);
        sync.link_with(&ix.lock_ok(), &top, Some(Mode::Both), Some(true))
            .unwrap();
        b.sync
            .link_with(&b.ix.lock_ok(), &top, Some(Mode::Both), Some(true))
            .unwrap();
        let round = || {
            for _ in 0..3 {
                sync.step(&ix, &|_| {}).unwrap();
                sync.files_step(&ix, &|_| {}).unwrap();
                sync.step(&ix, &|_| {}).unwrap();
                b.round();
            }
        };
        round();
        assert!(b.ix.lock_ok().get(&o).is_some());
        // Something to send; while it is sent, the item deleted for every campus as a
        // request deletes it (the index held).
        ix.lock_ok().items.get_mut(&w).unwrap().title = "Hello".into();
        let (i2, s2, o2) = (ix.clone(), sync.clone(), o.clone());
        *hooked.hook.lock_ok() = Some(Box::new(move || {
            let mut ix = i2.lock_ok();
            ix.delete(&o2, "DESK (ann)").unwrap();
            s2.deleted_by(std::slice::from_ref(&o2), "DESK (ann)", true);
        }));
        sync.step(&ix, &|_| {}).unwrap();
        assert!(hooked.hook.lock_ok().is_none(), "nothing was sent");
        round();
        assert!(b.ix.lock_ok().get(&o).is_none(), "the delete stayed here");
        assert!(b.ix.lock_ok().trash().iter().any(|t| t.entry.id == o));
        assert!(sync.left(&top).unwrap().is_empty());
        let d = b.sync.deleted_here(&top).unwrap();
        assert_eq!(
            (&d[0]["id"], &d[0]["by"], &d[0]["everywhere"]),
            (&json!(o), &json!("DESK (ann)"), &json!(true))
        );
    }
}
