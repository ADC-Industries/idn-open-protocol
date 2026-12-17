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
}

/// One holder's pins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Pins {
    ids: BTreeSet<String>,
    sets: BTreeSet<String>,
}

/// At most this many pins (items and sets) a holder…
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
        st.links.entry(set.to_owned()).or_default().mode = mode;
        self.save(&st);
        Ok(())
    }

    /// The synced sets with their state: `{"campus", "name", "index_in_hours", "folder",
    /// "on_demand", "place" (whether there is one), "sets":
    /// [{"set", "mode", "campuses": [{"id", "name"}], "fetching", "failed",
    /// "needs_choice"}]}`.
    pub fn status(&self) -> Value {
        let st = self.state.lock_ok();
        let sets: Vec<Value> = st
            .links
            .iter()
            .map(|(id, l)| {
                let campuses: Vec<Value> = l
                    .far
                    .iter()
                    .map(|(c, a)| json!({"id": c, "name": a["name"]}))
                    .collect();
                json!({"set": id, "mode": l.mode.name(), "campuses": campuses,
                    "fetching": l.fetch.len(),
                    "failed": l.fetch.values().filter(|f| !f.why.is_empty()).count(),
                    "needs_choice": l.choices.keys().collect::<Vec<_>>()})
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
    /// campus's stays. Either is sent on as the item's state from now on.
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
        l.choices.remove(id);
        let mine = ix.items.get(id).map(|e| hash(&item_json(e)));
        if theirs {
            put_item(ix, l, id, &c);
            // (Sent on as made against this campus's version.)
            match mine {
                Some(h) => l.base.insert(id.to_owned(), h),
                None => l.base.remove(id),
            };
        } else {
            // (Sent on as made against theirs.)
            l.base.insert(id.to_owned(), hash(&c["now"]));
        }
        ix.tell("chosen", id, Some(json!({"theirs": theirs})));
        // (Kept by the caller once the index is: [`SetSync::save_state`].)
        Ok(())
    }

    /// The sync's state written (after the index it goes with).
    pub fn save_state(&self) {
        self.save(&self.state.lock_ok());
    }

    /// `holder`'s pins: `how` `set` (all of them, as given), `add` or `remove`, items `ids`
    /// and sets `sets` (a pinned set's items and the sets under it). The holder's count
    /// of pins then.
    pub fn pins(
        &self,
        ix: &Index,
        holder: &str,
        how: &str,
        ids: &[String],
        sets: &[String],
    ) -> Result<usize, String> {
        if holder.is_empty() || holder.len() > 128 {
            return Err("holder: a name of up to 128 characters".into());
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
            }
            "add" => {
                p.ids.extend(ids);
                p.sets.extend(sets.iter().cloned());
            }
            "remove" => {
                for i in ids {
                    p.ids.remove(&i);
                }
                for s in sets {
                    p.sets.remove(s);
                }
            }
            _ => return Err("how: set, add or remove".into()),
        }
        let n = p.ids.len() + p.sets.len();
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

    /// The synced sets in the place: `[{"set", "name", "campuses"}]` (to choose one to
    /// take).
    pub fn in_place(&self) -> io::Result<Vec<Value>> {
        self.asked.store(
            idn_common::epoch::secs(),
            std::sync::atomic::Ordering::Relaxed,
        );
        let Some(p) = self.place() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for set in p.list("")? {
            let campuses = p.list(&format!("{set}/c"))?;
            let mut name = Value::Null;
            for c in &campuses {
                if let Some(a) = p
                    .get(&format!("{set}/c/{c}/about"))?
                    .and_then(|b| decode(&b))
                {
                    name = a["set"].clone();
                    break;
                }
            }
            if !campuses.is_empty() {
                out.push(json!({"set": set, "name": name, "campuses": campuses.len()}));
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
                            ..Out::default()
                        }
                    };
                    (t.clone(), out)
                })
                .collect()
        };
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
            let mut st = self.state.lock_ok();
            if let Some(l) = st.links.get_mut(&top) {
                l.next = n;
                for (id, h) in out.base {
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
                dirty |= n != next || told;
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
        let mut came: Vec<(String, Incoming)> = Vec::new();
        for (top, read, takes) in tops {
            let mut inc = Incoming::default();
            for c in place.list(&format!("{top}/c"))? {
                if c == campus {
                    continue;
                }
                let dir = format!("{top}/c/{c}");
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
                let mut recs = VecDeque::new();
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
                        last = Some(n);
                        continue;
                    };
                    recs.extend(rs);
                    last = Some(n);
                }
                let about = place.get(&format!("{dir}/about"))?.and_then(|b| decode(&b));
                inc.campuses.push((c, recs, last, about));
            }
            came.push((top, inc));
        }
        let mut ix = index.lock_ok();
        let mut st = self.state.lock_ok();
        let mut changed = false;
        for (top, inc) in came {
            let Some(l) = st.links.get_mut(&top) else {
                continue;
            };
            // (Kept again only when something came or a campus said something new.)
            dirty |= inc.campuses.iter().any(|(c, recs, last, about)| {
                !recs.is_empty()
                    || (last.is_some() && l.read.get(c) != last.as_ref())
                    || about.as_ref().is_some_and(|a| l.far.get(c) != Some(a))
            });
            changed |= take_in(&mut ix, &top, &campus, l, inc);
        }
        if changed || dirty {
            // Marks other campuses hold: a delete here warns about them.
            ix.far_marks = far_marks(&st);
        }
        dirty |= settle_fetches(&ix, &mut st);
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

/// The items kept here on-demand ([`asked_ids`]). `None`: not on-demand, every item kept.
fn kept_ids(ix: &Index, st: &State) -> Option<BTreeSet<String>> {
    st.on_demand.then(|| asked_ids(ix, st))
}

/// The items pinned (items, and the items of pinned sets and the sets under them) and
/// asked for, with their attachments: fetched whatever their size.
fn asked_ids(ix: &Index, st: &State) -> BTreeSet<String> {
    let mut k: BTreeSet<String> = st.wanted.clone();
    for p in st.pins.values() {
        k.extend(p.ids.iter().map(|i| ix.resolve(i).to_owned()));
        for s in &p.sets {
            k.extend(link_items(ix, &descendants(ix, s)));
        }
    }
    let att: Vec<String> = k
        .iter()
        .flat_map(|i| ix.attachments_of(i).into_iter().map(|(a, _)| a))
        .collect();
    k.extend(att);
    k
}

/// On-demand, files of synced items let go of until `enough` (each still listed, `away`,
/// fetched again when pinned or asked for): never one pinned, asked for or held in use
/// (here or at another campus), nor one used within the trash's days, nor one the place
/// isn't known to have (sent from here or fetched from it: one no campus sent can't come
/// back), nor one on an indexed share the library may not write to; the least recently
/// used first. How many.
fn let_go(ix: &mut Index, st: &State, enough: &dyn Fn() -> bool) -> usize {
    let Some(kept) = kept_ids(ix, st) else {
        return 0;
    };
    let old = idn_common::epoch::secs().saturating_sub(ix.trash_days() * 86_400);
    let mut synced = BTreeSet::new();
    for top in st.links.keys() {
        synced.extend(link_items(ix, &descendants(ix, top)));
    }
    let mut cands: Vec<(u64, String)> = synced
        .into_iter()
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
                && last < old)
                .then_some((last, id))
        })
        .collect();
    cands.sort();
    let mut n = 0;
    for (_, id) in cands {
        if enough() {
            break;
        }
        let Some(f) = ix.items.get(&id).and_then(|e| ix.full(&e.path)) else {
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
    }
    n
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
    /// `add` or `remove`, items `ids` and sets `sets`. The holder's count of pins.
    pub fn pins(
        &self,
        holder: &str,
        how: &str,
        ids: &[String],
        sets: &[String],
    ) -> io::Result<usize> {
        let v = json!({"holder": holder, "how": how, "ids": ids, "sets": sets});
        let r = self.ask_json(crate::kinds::PINS, v.to_string().as_bytes())?;
        Ok(r["count"].as_u64().unwrap_or(0) as usize)
    }

    /// Items here only as entries (`not_local`, `too_big` ones too) fetched now: how many
    /// are on their way.
    pub fn fetch_here(&self, ids: &[String]) -> io::Result<usize> {
        let v = json!({ "ids": ids });
        let r = self.ask_json(crate::kinds::FETCH, v.to_string().as_bytes())?;
        Ok(r["fetching"].as_u64().unwrap_or(0) as usize)
    }

    /// Settles item `id` another campus changed while this one did too: `theirs` takes
    /// the other campus's version. The item as it is now.
    pub fn choose(&self, id: &str, theirs: bool) -> io::Result<Value> {
        let v = json!({"id": id, "take": if theirs { "theirs" } else { "mine" }});
        self.ask_json(crate::kinds::CHOOSE, v.to_string().as_bytes())
    }
}

/// `records` in batches of at most [`BATCH_MAX`] records and [`BATCH_BYTES`] bytes (one
/// record larger than that alone is left out, said in the log: no campus could read it).
fn batches(records: &[Value]) -> Vec<Vec<Value>> {
    let mut out: Vec<Vec<Value>> = Vec::new();
    let mut cur: Vec<Value> = Vec::new();
    let mut bytes = 0;
    for r in records {
        let size = encode(r).len();
        if size > BATCH_BYTES {
            idn_open_protocol::log::log(&format!(
                "library: sync: a change of {size} bytes left out (too large to send): {}",
                r["id"].as_str().unwrap_or("")
            ));
            continue;
        }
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
}

/// What changed in synced set `top` since it was last agreed.
fn outgoing(ix: &Index, top: &str, l: &Link, st: &State) -> Out {
    let mut out = Out::default();
    let Some(top_set) = ix.sets.get(top) else {
        return out;
    };
    let folder = top_set.name.clone();
    let sets = descendants(ix, top);
    for s in &sets {
        let j = set_json(&ix.sets[s]);
        if l.sets.get(s) != Some(&j) {
            out.records
                .push(json!({"k": "set", "id": s, "was": l.sets.get(s).map(hash),
                "now": j}));
            out.sets.push((s.clone(), Some(j)));
        }
    }
    for (s, was) in &l.sets {
        if !sets.contains(s) {
            out.records
                .push(json!({"k": "set_gone", "id": s, "was": hash(was)}));
            out.sets.push((s.clone(), None));
        }
    }
    let items = link_items(ix, &sets);
    for id in &items {
        let e = &ix.items[id];
        // (Not yet hashed, its bytes on their way in, or waiting for a choice: later.)
        if e.sha256.is_none() || l.fetch.contains_key(id) || l.choices.contains_key(id) {
            continue;
        }
        let j = item_json(e);
        let h = hash(&j);
        if l.base.get(id) != Some(&h) {
            let name = e.path.rsplit('/').next().unwrap_or(&e.path);
            out.records.push(
                json!({"k": "item", "id": id, "was": l.base.get(id), "now": j,
                "name": name, "folder": folder}),
            );
            out.base.push((id.clone(), Some(h)));
        }
    }
    for (id, was) in &l.base {
        if items.contains(id) {
            continue;
        }
        if let Some(to) = ix.aliases.get(id) {
            out.records
                .push(json!({"k": "alias", "from": id, "to": to}));
        } else if ix.trash.contains_key(id) || !ix.items.contains_key(id) {
            out.records
                .push(json!({"k": "item_gone", "id": id, "was": was}));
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
}

/// Takes in what came for synced set `top`. A change made against a state this campus
/// hasn't seen yet waits while another campus's changes that may bring it are taken in;
/// what is left then is a choice to make. Whether the index changed.
fn take_in(ix: &mut Index, top: &str, me: &str, l: &mut Link, inc: Incoming) -> bool {
    let mut changed = false;
    let mut queues: Vec<(String, VecDeque<Value>)> = Vec::new();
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
                match take_one(ix, top, me, l, c, r, false) {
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
        changed |= take_one(ix, top, me, l, c, &r, true).unwrap_or(false);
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
    match r["k"].as_str().unwrap_or("") {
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
            if mine.as_deref() == Some(n.as_str()) {
                l.base.insert(id.clone(), n);
                l.choices.remove(&id);
                return Some(false);
            }
            let clean = mine == base;
            if clean && (was == base || (mine.is_none() && !ix.trash.contains_key(&id))) {
                put_item(ix, l, &id, r);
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
            // (Changed here meanwhile, or used here: kept, and sent again as new.)
            if Some(&mine) != base.as_ref() || used_here(ix, top, l, &id) {
                return Some(false);
            }
            Some(trash(ix, &id, None).is_ok())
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
            let mine = ix.sets.get(&id).map(set_json);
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
            // (Whether this campus made a layout of its own since both last agreed.)
            let mut own_layout = false;
            let taken = match &mine {
                // Changed here since (sent or not): merged from where both started, what
                // each side added and removed kept. The same at both campuses: the one
                // with the lower id's version first.
                Some(m)
                    if base.as_ref() != Some(m) || was != base.as_ref().map(hash).as_deref() =>
                {
                    let anc = was
                        .and_then(|w| l.hist.get(&id)?.iter().find(|h| hash(h) == w).cloned())
                        .unwrap_or_else(|| common(m, now));
                    own_layout = !m["layout"].is_null() && lists(&anc) != lists(m);
                    if me < from {
                        merge_sets(&anc, now, m)
                    } else {
                        merge_sets(&anc, m, now)
                    }
                }
                _ => now.clone(),
            };
            // (Not taken in, the library full of sets: not agreed either, so this campus
            // never sends it on as deleted.)
            if mine.as_ref() != Some(&taken) && !put_set(ix, &id, &taken, top) {
                return Some(false);
            }
            // A layout made here since both agreed, and the other campus's newer one
            // held: said, so whoever made the one here can be told.
            if let Some(m) = &mine
                && own_layout
                && taken["layout_at"] != m["layout_at"]
                && lists(&taken) != lists(m)
            {
                let campus = l
                    .far
                    .get(from)
                    .and_then(|a| a["name"].as_str())
                    .filter(|n| !n.is_empty())
                    .unwrap_or(from);
                let rev = ix.sets.get(&id).map_or(0, |s| s.rev);
                ix.note_with(
                    "set_changed",
                    &id,
                    Some(json!({"what": "layout", "rev": rev,
                        "replaced": {"at": m["layout_at"], "by": {"campus": campus}}})),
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
            Some(drop_set(ix, &id))
        }
        _ => Some(false),
    }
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
    // Entries that came in beside one changed here too: said, for whoever picks.
    let conflicts: Vec<String> = ix.sets.get(id).map_or(Vec::new(), |s| {
        s.entries
            .values()
            .filter(|e| {
                e.conflict_of.is_some()
                    && old.as_ref().is_none_or(|o| !o.entries.contains_key(&e.id))
            })
            .map(|e| e.id.clone())
            .collect()
    });
    if !conflicts.is_empty() {
        ix.note_with(
            "set_changed",
            id,
            Some(json!({"what": "entries", "rev": rev, "added": conflicts,
                "conflicts": conflicts})),
        );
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
        while h.len() > 8 {
            h.pop_front();
        }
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
    }
    out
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

/// The entries of `mine` and `theirs` as one, from where both started (`base`): one that
/// only one side changed, added or took away is as that side has it. One both changed,
/// each its own way, is kept twice: `theirs` under its id, `mine` beside it under an id
/// made from both (the same at every campus), saying whose second it is (`conflict_of`).
/// One a side took away and the other changed stays, as changed. The merged entries, and
/// the seconds made (each with the entry it stands beside).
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
    for id in ids {
        let of = |v: &Value| v["entries"].get(id.as_str()).cloned();
        let (b, m, t) = (of(base), of(mine), of(theirs));
        let one = if m == b || m == t {
            t
        } else if t == b {
            m
        } else {
            match (m, t) {
                (Some(m), Some(t)) => {
                    let second = idn_common::hex::hex(
                        &Sha256::digest(format!("{id}{}", canonical(&m)).as_bytes())[..8],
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

/// The layout and folders of `mine` and `theirs` as one: the newest whole (`layout_at`;
/// `theirs` when they are as new), and what the older side made since `base` that the
/// newest doesn't place put at the end of the folder it was made in, or of the top when
/// the newest has no such folder; a folder only the older side has is kept, at the end
/// of its parent, when it holds any of those. Into `out` (`folders`, `layout`,
/// `layout_at`).
fn merge_layout(out: &mut Value, base: &Value, mine: &Value, theirs: &Value) {
    let at = |v: &Value| v["layout_at"].as_u64().unwrap_or(0);
    let (new, old) = if at(mine) > at(theirs) {
        (mine, theirs)
    } else {
        (theirs, mine)
    };
    let mut layout = lists(new);
    let mut folders: Map<String, Value> = new["folders"].as_object().cloned().unwrap_or_default();
    let was = placed(base);
    let now: BTreeSet<String> = layout.values().flatten().cloned().collect();
    let old_lists = lists(old);
    let old_folder = |id: &str| old["folders"].get(id).filter(|f| f.is_object());
    // What the older side placed since, and the newest places nowhere.
    let made: Vec<(&String, &String)> = old_lists
        .iter()
        .flat_map(|(f, l)| l.iter().map(move |x| (f, x)))
        .filter(|(_, x)| !was.contains(*x) && !now.contains(*x))
        .collect();
    // The older side's own folders that hold any of it (and those they are in).
    let mut kept: Vec<String> = Vec::new();
    for (f, x) in &made {
        if old_folder(x).is_some() {
            continue;
        }
        let mut at = f.as_str();
        while !at.is_empty() && !folders.contains_key(at) && !kept.iter().any(|k| k == at) {
            // (One both had, that the newest took away, stays away.)
            if old_folder(at).is_none() || was.contains(at) || kept.len() > index::MAX_SET_FOLDERS {
                break;
            }
            kept.push(at.to_owned());
            at = list_of(&old_lists, at).unwrap_or("");
        }
    }
    for f in kept.iter().rev() {
        let parent = list_of(&old_lists, f)
            .filter(|p| p.is_empty() || folders.contains_key(*p))
            .unwrap_or("")
            .to_owned();
        let mut folder = old_folder(f).cloned().unwrap_or_default();
        folder["parent"] = if parent.is_empty() {
            Value::Null
        } else {
            json!(parent)
        };
        folders.insert(f.clone(), folder);
        layout.entry(parent).or_default().push(f.clone());
        layout.entry(f.clone()).or_default();
    }
    for (f, x) in made {
        if old_folder(x).is_some() {
            // (A folder of the older side's with nothing new in it goes with its layout.)
            continue;
        }
        let to = if f.is_empty() || folders.contains_key(f.as_str()) {
            f.clone()
        } else {
            String::new()
        };
        layout.entry(to).or_default().push(x.clone());
    }
    out["folders"] = Value::Object(folders);
    out["layout"] = json!(layout);
    out["layout_at"] = json!(at(new));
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
                        "base": l.base, "sets": l.sets, "hist": l.hist, "choices": l.choices,
                        "far": l.far,
                        "told": l.told, "files": l.files, "fetch": fetch, "missing": l.missing}),
                )
            })
            .collect();
        json!({"campus": self.campus, "name": self.name, "index_in_hours": self.index_in_hours,
            "folder": self.folder, "on_demand": self.on_demand,
            "pins": self.pins.iter().map(|(h, p)| (h.clone(), json!({"ids": p.ids, "sets": p.sets})))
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
                        .map(|(i, h)| (i, h.as_array().cloned().unwrap_or_default().into()))
                        .collect(),
                    choices: map(&l["choices"]).into_iter().collect(),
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Both))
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Both))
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
                .link(&c.ix.lock_ok(), &top, Some(Mode::Both))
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
                c.sync.link(&c.ix.lock_ok(), s, Some(Mode::Both)).unwrap();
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Both))
            .unwrap();
        b.sync
            .link(&b.ix.lock_ok(), &top, Some(Mode::Both))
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Publish))
            .unwrap();
        b.sync
            .link(&b.ix.lock_ok(), &top, Some(Mode::Take))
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Both))
            .unwrap();
        b.sync
            .link(&b.ix.lock_ok(), &top, Some(Mode::Both))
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Both))
            .unwrap();
        b.sync
            .link(&b.ix.lock_ok(), &top, Some(Mode::Both))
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Publish))
            .unwrap();
        b.sync.set_options(None, None, None, Some(true)).unwrap();
        b.sync
            .link(&b.ix.lock_ok(), &top, Some(Mode::Take))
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
                .pins(&ix, "show", "set", &[], std::slice::from_ref(&sub))
                .unwrap(),
            1
        );
        assert!(b.sync.pins(&ix, "show", "nope", &[], &[]).is_err());
        assert_eq!(b.sync.fetch(&ix, std::slice::from_ref(&three)), 1);
        drop(ix);
        b.round();
        let ix = b.ix.lock_ok();
        assert!(ix.get(&one).unwrap().away);
        assert!(!ix.get(&two).unwrap().away && !ix.get(&three).unwrap().away);
        assert_eq!(b.sync.space(&ix)["not_local"], 1);
        assert_eq!(b.sync.space(&ix)["pinned"], 1);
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Publish))
            .unwrap();
        b.sync
            .link(&b.ix.lock_ok(), &top, Some(Mode::Take))
            .unwrap();
        a.round();
        b.round();
        b.sync.set_options(None, None, None, Some(true)).unwrap();
        let mut ix = b.ix.lock_ok();
        let id = |n: &str| id_of(&ix, &format!("All/{n}.mp4"));
        let (old, older, pinned, held) = (id("Old"), id("Older"), id("Pinned"), id("Held"));
        b.sync
            .pins(&ix, "show", "set", std::slice::from_ref(&pinned), &[])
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Publish))
            .unwrap();
        b.sync
            .link(&b.ix.lock_ok(), &top, Some(Mode::Take))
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Publish))
            .unwrap();
        b.sync
            .link(&b.ix.lock_ok(), &top, Some(Mode::Take))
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
            .link(&a.ix.lock_ok(), &top, Some(Mode::Publish))
            .unwrap();
        a.round();
        let b = Campus::new(&lb, "South", &place);
        assert_eq!(b.sync.in_place().unwrap()[0]["name"], "Shared");
        assert!(
            b.sync
                .link(&b.ix.lock_ok(), "nope", Some(Mode::Take))
                .is_err()
        );
        b.sync
            .link(&b.ix.lock_ok(), &top, Some(Mode::Take))
            .unwrap();
        b.round();
        assert_eq!(b.ix.lock_ok().top_sets, vec![top.clone()]);
        let campus = b.sync.status()["campus"].clone();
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

    /// The newest layout holds whole; what the older side made since is put at the end
    /// of its folder, or of the top when the newest has no such folder, and a folder
    /// only the older side has is kept when it holds any of it.
    #[test]
    fn the_newest_layout_holds_and_nothing_made_is_lost() {
        let base = rich(
            &[entry(E1, "One"), entry(E2, "Two")],
            &[(F1, "Songs")],
            json!({"": [F1, M1], F1: [E1, E2]}),
            10,
        );
        // Here, later: the folder's order turned round, the item moved into it.
        let mine = rich(
            &[entry(E1, "One"), entry(E2, "Two")],
            &[(F1, "Songs")],
            json!({"": [F1], F1: [E2, E1, M1]}),
            30,
        );
        // There, earlier: a new entry in the folder, and a new folder with one in it.
        let theirs = rich(
            &[entry(E1, "One"), entry(E2, "Two"), entry(E3, "Three")],
            &[(F1, "Songs"), (F2, "Readings")],
            json!({"": [M1, F1, F2], F1: [E1, E2], F2: [E3]}),
            20,
        );
        let got = merge_sets(&base, &mine, &theirs);
        assert_eq!(got["layout_at"], 30);
        assert_eq!(got["layout"][F1], json!([E2, E1, M1]));
        assert_eq!(got["layout"][""], json!([F1, F2]));
        assert_eq!(got["layout"][F2], json!([E3]));
        assert_eq!(got["folders"][F2]["name"], "Readings");
        assert!(got["entries"].get(E3).is_some());
        // The other way round (theirs the newest): the same holds.
        let got = merge_sets(&base, &theirs, &mine);
        assert_eq!(got["layout"][F1], json!([E2, E1, M1]));
        assert_eq!(got["layout"][F2], json!([E3]));
        // Made in a folder the newest took away: at the end of the top.
        let no_folder = rich(
            &[entry(E1, "One"), entry(E2, "Two")],
            &[],
            json!({"": [M1, E1, E2]}),
            40,
        );
        let into_folder = rich(
            &[entry(E1, "One"), entry(E2, "Two"), entry(E3, "Three")],
            &[(F1, "Songs")],
            json!({"": [F1, M1], F1: [E1, E2, E3]}),
            20,
        );
        let got = merge_sets(&base, &no_folder, &into_folder);
        assert_eq!(got["layout"], json!({"": [M1, E1, E2, E3]}));
        assert_eq!(got["folders"], json!({}));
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

    /// A set's entries, folders and layout travel with it, an entry's item as an item
    /// of the set does; an entry changed at both campuses is kept twice at both, the
    /// same; the newest layout holds at both, what the other campus made put at its end,
    /// and the campus whose layout was dropped is told.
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
                .link(&c.ix.lock_ok(), &top, Some(Mode::Both))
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
                changes.iter().any(|x| x
                    .detail
                    .as_ref()
                    .is_some_and(|d| d["conflicts"] == json!([second]))),
                "no conflict said"
            );
        }

        // South turns the folder's order round; North, earlier, adds an entry to it.
        {
            let mut ix = a.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            s.entries.insert(E3.into(), entry(E3, "Reading", None));
            s.layout.get_mut(F1).unwrap().insert(0, E3.to_owned());
            s.layout_at = 200;
            s.settle();
        }
        {
            let mut ix = b.ix.lock_ok();
            let s = ix.sets.get_mut(&top).unwrap();
            s.layout.get_mut(F1).unwrap().reverse();
            s.layout_at = 300;
            s.settle();
        }
        rounds();
        assert_eq!(agreed(&a), agreed(&b));
        {
            let ix = a.ix.lock_ok();
            let s = &ix.sets[&top];
            // South's order whole, North's new entry at the folder's end.
            assert_eq!(s.layout[F1], [E2, second.as_str(), E1, E3]);
            assert_eq!(s.layout_at, 300);
            // North, whose order was dropped, is told whose holds.
            let (changes, _, _) = ix.changes(0);
            let told = changes
                .iter()
                .filter_map(|x| x.detail.as_ref())
                .find(|d| d["what"] == "layout" && !d["replaced"].is_null())
                .expect("the dropped layout said");
            assert_eq!(
                told["replaced"],
                json!({"at": 200, "by": {"campus": "South"}})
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
}
