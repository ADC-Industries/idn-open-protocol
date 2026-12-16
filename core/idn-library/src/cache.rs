//! A show box's local copies of library items (media library v2: IDN
//! moves the data around and provides the cache helper). Live output plays only from
//! local disk, so each program on the box says what it must keep (`pins`: item ids by
//! holder, as in-use marks are; `pin_kinds`: every item of a kind, fonts say; scheduled
//! media, what is live or about to be) and asks for others when needed (`want`). An item
//! is pinned while any holder pins it. The cache fetches them from the library (resumed,
//! checked), says each item's state under the library's names (local, fetching with
//! progress, not local, failed; and its own waiting and missing), fetches a copy again
//! when the library's item changed (its SHA-256 or size), and makes room when over its
//! cap by removing unpinned copies, least recently used first. An id merged into another
//! item (an alias) answers as the kept item's copy: never a second download of one file.
//! Opening never waits: [`Cache::path`] answers at once, `None` when not here. Kept in
//! `cache.json` in its folder.

use super::{Catalog, Library};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often the library is asked what changed ([`Library::changes`]; the items that did
/// are read again).
pub const CHANGES_EVERY: Duration = Duration::from_secs(5);
/// How often the whole catalog is read again while the library doesn't answer what
/// changed (away a moment).
pub const CATALOG_EVERY: Duration = Duration::from_secs(30);
/// At most this many items pinned by one holder ([`Cache::pins`]).
pub const MAX_PINS: usize = 10_000;
/// At most this many holders pinning items or kinds ([`Cache::pins`],
/// [`Cache::pin_kinds`]).
pub const MAX_HOLDERS: usize = 64;
/// At most this many kinds pinned by one holder ([`Cache::pin_kinds`]).
pub const MAX_KINDS: usize = 16;
/// A holder's name: at most this many bytes.
const MAX_HOLDER_NAME: usize = 128;
/// A kind's name: at most this many bytes.
const MAX_KIND_NAME: usize = 32;
/// At most this many changed items are asked for one by one; more: the catalog read whole.
const CHANGES_ONE_BY_ONE: usize = 64;
/// The cache's own file in its folder.
const CACHE_FILE: &str = "cache.json";

/// Where an item stands in the cache ([`Cache::state`]); the names are the library's.
#[derive(Debug, Clone, PartialEq)]
pub enum ItemState {
    /// Here, ready to play: its file.
    Local(PathBuf),
    /// Being copied: bytes so far and in all.
    Fetching {
        /// Bytes copied.
        done: u64,
        /// Bytes in all.
        total: u64,
    },
    /// Wanted or pinned, waiting its turn (or asked for and not yet looked for in the
    /// library: [`Cache::want`] and [`Cache::pins`] make the cache look at once).
    Waiting,
    /// Pinned or wanted, and not in the library (deleted, or not there yet).
    Missing,
    /// The last copy failed, and why (it is tried again).
    Failed(String),
    /// Not here, and neither pinned nor wanted (any id the cache knows nothing of).
    NotLocal,
}

impl ItemState {
    /// Its name: `local`, `fetching`, `waiting`, `missing`, `failed` or `not_local`.
    pub fn name(&self) -> &'static str {
        match self {
            ItemState::Local(_) => "local",
            ItemState::Fetching { .. } => "fetching",
            ItemState::Waiting => "waiting",
            ItemState::Missing => "missing",
            ItemState::Failed(_) => "failed",
            ItemState::NotLocal => "not_local",
        }
    }

    /// As a program's API says it: `{"state"}`, with `path` (local), `done` and `total`
    /// (fetching) or `why` (failed).
    pub fn to_json(&self) -> Value {
        let mut v = json!({"state": self.name()});
        match self {
            ItemState::Local(p) => v["path"] = json!(p.to_string_lossy()),
            ItemState::Fetching { done, total } => {
                v["done"] = json!(done);
                v["total"] = json!(total);
            }
            ItemState::Failed(why) => v["why"] = json!(why),
            _ => {}
        }
        v
    }
}

/// How the pinned items stand ([`Cache::space`], [`Cache::space_of`]): "3 of 40 not on
/// this box".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Space {
    /// Items pinned.
    pub pinned: usize,
    /// Of those, here.
    pub local: usize,
    /// Of those, not here (waiting, being fetched, failed or missing in the library).
    pub not_local: usize,
    /// Every copy kept, pinned or not.
    pub copies: usize,
    /// The bytes every copy takes.
    pub bytes_used: u64,
    /// The cache's size cap in bytes.
    pub cap: u64,
}

impl Space {
    /// As a program's API says it.
    pub fn to_json(&self) -> Value {
        json!({
            "pinned": self.pinned, "local": self.local, "not_local": self.not_local,
            "copies": self.copies, "bytes_used": self.bytes_used, "cap": self.cap,
        })
    }
}

/// A copy kept.
#[derive(Debug, Clone)]
struct Copy {
    file: String,
    size: u64,
    sha256: Option<String>,
    /// When last used (Unix seconds): the oldest unpinned go first.
    used: u64,
}

#[derive(Default)]
struct State {
    copies: BTreeMap<String, Copy>,
    /// What each holder pins: item ids as given (an alias kept as given, answering as
    /// the item it was merged into), and kinds of item.
    pins: BTreeMap<String, BTreeSet<String>>,
    kinds: BTreeMap<String, BTreeSet<String>>,
    /// Every item pinned, by the id the library keeps it under ([`State::repin`]).
    pinned: BTreeSet<String>,
    /// Ids merged into another item → the kept item's id (from the catalog).
    alias: BTreeMap<String, String>,
    wanted: VecDeque<String>,
    fetching: Option<(String, u64, u64)>,
    failed: BTreeMap<String, (String, Instant)>,
    catalog: Option<Catalog>,
    /// When the library was last asked (its changes), and when the catalog was last
    /// read whole.
    catalog_at: Option<Instant>,
    whole_at: Option<Instant>,
    /// Items asked for (wanted or pinned) the catalog didn't have, by when they were
    /// asked (`asks`): `Waiting`, not `Missing`, until the library has been asked since.
    unseen: BTreeMap<String, u64>,
    asks: u64,
    /// The library to be asked at once (an item asked for the catalog doesn't have).
    look_now: bool,
}

/// What a change of one holder's pins did ([`State::set_pins`]).
struct PinChange {
    /// The holder's pins now.
    count: usize,
    /// Whether anything changed (a `set` of the same list changes nothing).
    changed: bool,
    /// Items pinned now that weren't before.
    new: Vec<String>,
}

impl State {
    /// As kept in `cache.json`.
    fn to_json(&self) -> Value {
        json!({
            "pins": self.pins,
            "kinds": self.kinds,
            "copies": self.copies.iter().map(|(id, c)| json!({"id": id, "file": c.file,
                "size": c.size, "sha256": c.sha256, "used": c.used})).collect::<Vec<_>>(),
        })
    }

    /// Read back from `cache.json` in `dir` (copies whose file is gone left out). A file
    /// from before pins by holder (one `pinned` list): its pins as holder "".
    fn from_json(v: &Value, dir: &Path) -> State {
        let mut st = State::default();
        for c in v["copies"].as_array().into_iter().flatten() {
            let (Some(id), Some(file)) = (c["id"].as_str(), c["file"].as_str()) else {
                continue;
            };
            if dir.join(file).is_file() {
                st.copies.insert(
                    id.to_owned(),
                    Copy {
                        file: file.to_owned(),
                        size: c["size"].as_u64().unwrap_or(0),
                        sha256: c["sha256"].as_str().map(str::to_owned),
                        used: c["used"].as_u64().unwrap_or(0),
                    },
                );
            }
        }
        if v["pins"].is_object() {
            st.pins = by_holder(&v["pins"], MAX_PINS);
        } else {
            let old = strings(&v["pinned"], MAX_PINS);
            if !old.is_empty() {
                st.pins.insert(String::new(), old);
            }
        }
        st.kinds = by_holder(&v["kinds"], MAX_KINDS);
        st.repin();
        st
    }

    /// Items just asked for: those the catalog doesn't have are looked for at once.
    fn asked<'a>(&mut self, ids: impl IntoIterator<Item = &'a String>) {
        self.asks += 1;
        for id in ids {
            if self.catalog.as_ref().is_some_and(|c| c.item(id).is_none()) {
                self.unseen.insert(id.clone(), self.asks);
                self.look_now = true;
            }
        }
    }

    /// The id item `id` is kept under: the item an alias was merged into, else itself.
    fn kept(&self, id: &str) -> String {
        self.alias.get(id).cloned().unwrap_or_else(|| id.to_owned())
    }

    /// Whether `holder` may pin: a name within bounds, and room for one more holder when
    /// it is new.
    fn may_hold(&self, holder: &str, pinning: bool) -> Result<(), String> {
        if holder.len() > MAX_HOLDER_NAME {
            return Err(format!(
                "a holder's name is at most {MAX_HOLDER_NAME} bytes"
            ));
        }
        let known = self.pins.contains_key(holder) || self.kinds.contains_key(holder);
        let holders: BTreeSet<&String> = self.pins.keys().chain(self.kinds.keys()).collect();
        if pinning && !known && holders.len() >= MAX_HOLDERS {
            return Err(format!("at most {MAX_HOLDERS} holders pin items"));
        }
        Ok(())
    }

    /// Holder `holder`'s pins changed: `how` is `set` (the whole list, replacing its
    /// last), `add` or `remove`.
    fn set_pins(&mut self, holder: &str, how: &str, ids: &[String]) -> Result<PinChange, String> {
        let mut now = match how {
            "set" => BTreeSet::new(),
            "add" | "remove" => self.pins.get(holder).cloned().unwrap_or_default(),
            _ => return Err(format!("pins are set, added or removed, not {how:?}")),
        };
        if how == "remove" {
            for id in ids {
                now.remove(id);
            }
        } else {
            now.extend(ids.iter().filter(|id| !id.is_empty()).cloned());
        }
        if now.len() > MAX_PINS {
            return Err(format!("at most {MAX_PINS} items pinned by one holder"));
        }
        self.may_hold(holder, !now.is_empty())?;
        let count = now.len();
        if self
            .pins
            .get(holder)
            .map_or(now.is_empty(), |had| *had == now)
        {
            return Ok(PinChange {
                count,
                changed: false,
                new: Vec::new(),
            });
        }
        let new: BTreeSet<String> = now
            .iter()
            .map(|id| self.kept(id))
            .filter(|id| !self.pinned.contains(id))
            .collect();
        if now.is_empty() {
            self.pins.remove(holder);
        } else {
            self.pins.insert(holder.to_owned(), now);
        }
        self.repin();
        Ok(PinChange {
            count,
            changed: true,
            new: new.into_iter().collect(),
        })
    }

    /// Holder `holder`'s kinds pinned (replacing its last; none: no kind): whether that
    /// changed anything.
    fn set_kinds(&mut self, holder: &str, kinds: &[String]) -> Result<bool, String> {
        let now: BTreeSet<String> = kinds.iter().filter(|k| !k.is_empty()).cloned().collect();
        if now.len() > MAX_KINDS {
            return Err(format!("at most {MAX_KINDS} kinds pinned by one holder"));
        }
        if let Some(k) = now.iter().find(|k| k.len() > MAX_KIND_NAME) {
            return Err(format!("not a kind of item: {k:?}"));
        }
        self.may_hold(holder, !now.is_empty())?;
        if self
            .kinds
            .get(holder)
            .map_or(now.is_empty(), |had| *had == now)
        {
            return Ok(false);
        }
        if now.is_empty() {
            self.kinds.remove(holder);
        } else {
            self.kinds.insert(holder.to_owned(), now);
        }
        self.repin();
        Ok(true)
    }

    /// The items `holder` pins (every holder's: `None`), by the ids the library keeps them
    /// under: its ids, and the catalog's items of its kinds.
    fn pinned_by(&self, holder: Option<&str>) -> BTreeSet<String> {
        let of = |h: &str| holder.is_none_or(|x| x == h);
        let mut out: BTreeSet<String> = self
            .pins
            .iter()
            .filter(|(h, _)| of(h.as_str()))
            .flat_map(|(_, ids)| ids.iter().map(|id| self.kept(id)))
            .collect();
        let kinds: BTreeSet<&str> = self
            .kinds
            .iter()
            .filter(|(h, _)| of(h.as_str()))
            .flat_map(|(_, k)| k.iter().map(String::as_str))
            .collect();
        if !kinds.is_empty()
            && let Some(cat) = &self.catalog
        {
            out.extend(
                cat.items
                    .iter()
                    .filter(|it| kinds.contains(it.kind.as_str()))
                    .map(|it| it.id.clone()),
            );
        }
        out
    }

    /// The pinned items worked out again (pins, kinds or the catalog changed).
    fn repin(&mut self) {
        self.pinned = self.pinned_by(None);
    }

    /// The catalog changed: its aliases learnt, wanted items and copies under an id merged
    /// into another moved to the kept item, the pinned worked out again (new items of a
    /// pinned kind pinned as they appear).
    fn catalog_changed(&mut self, dir: &Path) {
        self.alias.clear();
        if let Some(cat) = &self.catalog {
            for it in &cat.items {
                for a in &it.aliases {
                    // (An id that is an item again, unmerged, answers as itself.)
                    if a != &it.id && cat.item(a).is_none() {
                        self.alias.insert(a.clone(), it.id.clone());
                    }
                }
            }
        }
        let mut wanted = VecDeque::new();
        for w in std::mem::take(&mut self.wanted) {
            let k = self.kept(&w);
            if !wanted.contains(&k) {
                wanted.push_back(k);
            }
        }
        self.wanted = wanted;
        self.rekey(dir);
        self.repin();
    }

    /// Copies kept under an id merged into another: moved to the kept item when they are
    /// its file and it has no copy yet, else removed (never two copies of one file).
    fn rekey(&mut self, dir: &Path) {
        let moved: Vec<(String, String)> = self
            .copies
            .keys()
            .filter_map(|id| Some((id.clone(), self.alias.get(id)?.clone())))
            .collect();
        for (from, to) in moved {
            let Some(cp) = self.copies.remove(&from) else {
                continue;
            };
            let same = !self.copies.contains_key(&to)
                && self
                    .catalog
                    .as_ref()
                    .and_then(|cat| cat.item(&to))
                    .is_some_and(|it| {
                        it.size == cp.size
                            && (it.sha256.is_none()
                                || cp.sha256.is_none()
                                || it.sha256 == cp.sha256)
                    });
            if same {
                self.copies.insert(to, cp);
            } else {
                let _ = std::fs::remove_file(dir.join(&cp.file));
            }
        }
    }

    /// How the items `holder` pins (every holder's: `None`) stand.
    fn space(&self, holder: Option<&str>, cap: u64) -> Space {
        let of;
        let ids = match holder {
            None => &self.pinned,
            Some(h) => {
                of = self.pinned_by(Some(h));
                &of
            }
        };
        let local = ids
            .iter()
            .filter(|id| self.copies.contains_key(*id))
            .count();
        Space {
            pinned: ids.len(),
            local,
            not_local: ids.len() - local,
            copies: self.copies.len(),
            bytes_used: self.copies.values().map(|c| c.size).sum(),
            cap,
        }
    }
}

/// The strings in JSON list `v` (empty ones left out), at most `max`.
fn strings(v: &Value, max: usize) -> BTreeSet<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
        .take(max)
        .collect()
}

/// Lists by holder in JSON object `v` (empty ones left out), at most `max` in each.
fn by_holder(v: &Value, max: usize) -> BTreeMap<String, BTreeSet<String>> {
    v.as_object()
        .into_iter()
        .flatten()
        .take(MAX_HOLDERS)
        .map(|(h, x)| (h.clone(), strings(x, max)))
        .filter(|(_, s)| !s.is_empty())
        .collect()
}

/// A show box's cache of library items; dropping it stops its work.
pub struct Cache {
    dir: PathBuf,
    cap: std::sync::atomic::AtomicU64,
    lib: Arc<Library>,
    state: Mutex<State>,
    wake: Condvar,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for Cache {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake.notify_all();
        // Not waited for when dropped on the worker itself (its last reference: waiting
        // would never end), nor while it copies a file (a big one takes minutes: it
        // returns once the copy ends, finding the cache gone).
        let fetching = self.state.lock_ok().fetching.is_some();
        if let Some(w) = self.worker.lock_ok().take()
            && w.thread().id() != std::thread::current().id()
            && !fetching
        {
            let _ = w.join();
        }
    }
}

impl Cache {
    /// The cache in `dir` (made if missing) of at most `cap` bytes, fetching from `lib`;
    /// the copies already there kept.
    pub fn open(dir: &Path, cap: u64, lib: Arc<Library>) -> io::Result<Arc<Cache>> {
        std::fs::create_dir_all(dir)?;
        // (One that can't be read is set aside and said, not written over at once.)
        let saved = idn_common::fsutil::load_saved(&dir.join(CACHE_FILE), |b| {
            serde_json::from_slice::<Value>(b).ok()
        })
        .unwrap_or_else(|why| {
            idn_open_protocol::log::log(&format!("library cache: {why}"));
            None
        });
        let st = saved.map(|v| State::from_json(&v, dir)).unwrap_or_default();
        // Copies it doesn't know of (its list lost, or a copy cut short) go: kept, they
        // were outside the cap for good. Only its own: an item id (16 hex
        // digits) and an ending, or a partial copy.
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.split('.').next().unwrap_or("");
                let ours = id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit());
                let known = st.copies.values().any(|c| c.file == name);
                if ours && !known && e.file_type().is_ok_and(|t| t.is_file()) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let c = Arc::new(Cache {
            dir: dir.to_owned(),
            cap: std::sync::atomic::AtomicU64::new(cap),
            lib,
            state: Mutex::new(st),
            wake: Condvar::new(),
            stop: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
        });
        let weak = Arc::downgrade(&c);
        let stop = c.stop.clone();
        let w = std::thread::Builder::new()
            .name("idn-library-cache".into())
            .spawn(move || work(weak, stop))?;
        *c.worker.lock_ok() = Some(w);
        Ok(c)
    }

    fn save(&self, st: &State) {
        let v = st.to_json();
        if let Err(e) =
            idn_common::fsutil::write_private(&self.dir.join(CACHE_FILE), v.to_string().as_bytes())
        {
            idn_open_protocol::log::log(&format!("library cache: saving: {e}"));
        }
    }

    /// The items this box must keep, as holder "" (replacing its set before): fetched if
    /// missing, never removed to make room. [`pins`](Self::pins) with `set`.
    pub fn pin(&self, ids: &[String]) {
        if let Err(e) = self.pins("", "set", ids) {
            idn_open_protocol::log::log(&format!("library cache: pinning: {e}"));
        }
    }

    /// Holder `holder`'s pins (a program, a show): `how` is `set` (the whole list,
    /// replacing its last; the same list again changes nothing), `add` or `remove`. An
    /// item is pinned while any holder pins it: fetched if missing, never removed to make
    /// room. An id merged into another pins the kept item. Its count of pins; refused
    /// beyond [`MAX_PINS`] for one holder or [`MAX_HOLDERS`] holders (an empty list frees
    /// the holder's place).
    pub fn pins(&self, holder: &str, how: &str, ids: &[String]) -> Result<usize, String> {
        let mut st = self.state.lock_ok();
        let ch = st.set_pins(holder, how, ids)?;
        if ch.changed {
            st.asked(&ch.new);
            self.save(&st);
            self.wake.notify_all();
        }
        Ok(ch.count)
    }

    /// Holder `holder` keeps every library item of kinds `kinds` here (`font`, `video`…;
    /// replacing its kinds before; none: no kind), the items of those kinds that appear
    /// later too. Refused beyond [`MAX_KINDS`] kinds or [`MAX_HOLDERS`] holders.
    pub fn pin_kinds(&self, holder: &str, kinds: &[String]) -> Result<(), String> {
        let mut st = self.state.lock_ok();
        if st.set_kinds(holder, kinds)? {
            self.save(&st);
            self.wake.notify_all();
        }
        Ok(())
    }

    /// Item `id` wanted now (not pinned): fetched before the pinned ones still missing,
    /// then kept while there is room. One the cache hasn't seen in the library yet (just
    /// added) is looked for at once, `Waiting` meanwhile. Never waits for the copy: see
    /// [`state`](Self::state) and [`path`](Self::path).
    pub fn want(&self, id: &str) {
        let mut st = self.state.lock_ok();
        let id = st.kept(id);
        if !st.copies.contains_key(&id) && !st.wanted.contains(&id) {
            st.wanted.push_back(id.clone());
            st.asked([&id]);
        }
        self.wake.notify_all();
    }

    /// The cache's size cap in bytes.
    pub fn set_cap(&self, bytes: u64) {
        self.cap.store(bytes, Ordering::Relaxed);
        self.wake.notify_all();
    }

    /// The bytes kept, and the cap.
    pub fn usage(&self) -> (u64, u64) {
        let st = self.state.lock_ok();
        (
            st.copies.values().map(|c| c.size).sum(),
            self.cap.load(Ordering::Relaxed),
        )
    }

    /// How every pinned item stands: pinned, here, not here, and the space.
    pub fn space(&self) -> Space {
        let st = self.state.lock_ok();
        st.space(None, self.cap.load(Ordering::Relaxed))
    }

    /// [`space`](Self::space) counting only what holder `holder` pins.
    pub fn space_of(&self, holder: &str) -> Space {
        let st = self.state.lock_ok();
        st.space(Some(holder), self.cap.load(Ordering::Relaxed))
    }

    /// The file to play item `id` from, if here (noted as used: kept longer). Answers at
    /// once: `None` when not here (nothing fetched: [`want`](Self::want) asks for it).
    pub fn path(&self, id: &str) -> Option<PathBuf> {
        let mut st = self.state.lock_ok();
        let id = st.kept(id);
        let c = st.copies.get_mut(&id)?;
        c.used = idn_common::epoch::secs();
        let p = self.dir.join(&c.file);
        p.is_file().then_some(p)
    }

    /// Where item `id` stands (at once; an id the cache knows nothing of: `NotLocal`).
    pub fn state(&self, id: &str) -> ItemState {
        let st = self.state.lock_ok();
        state_of(&self.dir, &st, &st.kept(id))
    }

    /// Every pinned, wanted or kept item and where it stands (each id a holder pinned
    /// listed as given, an alias too).
    pub fn states(&self) -> BTreeMap<String, ItemState> {
        let st = self.state.lock_ok();
        let ids: BTreeSet<&String> = st
            .pinned
            .iter()
            .chain(st.pins.values().flatten())
            .chain(st.wanted.iter())
            .chain(st.copies.keys())
            .collect();
        ids.into_iter()
            .map(|id| (id.clone(), state_of(&self.dir, &st, &st.kept(id))))
            .collect()
    }
}

/// Where item `id` (the id it is kept under) stands.
fn state_of(dir: &Path, st: &State, id: &str) -> ItemState {
    if let Some((f, done, total)) = &st.fetching
        && f == id
    {
        return ItemState::Fetching {
            done: *done,
            total: *total,
        };
    }
    if let Some(c) = st.copies.get(id) {
        return ItemState::Local(dir.join(&c.file));
    }
    if let Some((e, _)) = st.failed.get(id) {
        return ItemState::Failed(e.clone());
    }
    let asked = st.pinned.contains(id) || st.wanted.iter().any(|w| w == id);
    if !asked {
        return ItemState::NotLocal;
    }
    match &st.catalog {
        Some(c) if c.item(id).is_none() && !st.unseen.contains_key(id) => ItemState::Missing,
        _ => ItemState::Waiting,
    }
}

/// The cache's work: the catalog read now and then, stale copies dropped, the next item
/// fetched (wanted first, then pinned), room made.
fn work(cache: std::sync::Weak<Cache>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        let Some(c) = cache.upgrade() else { return };
        // The library's changes followed (the catalog read whole only at first, when
        // many changed or some were missed, or now and then while it doesn't answer).
        refresh(&c);
        // The next to fetch: wanted, then pinned, missing here and in the library.
        let next = {
            let mut st = c.state.lock_ok();
            let retry_ok = |st: &State, id: &str| {
                st.failed
                    .get(id)
                    .is_none_or(|(_, at)| at.elapsed() >= Duration::from_secs(30))
            };
            // (A copy here that is current; one outdated is fetched again.)
            let current = |st: &State, id: &str| {
                st.copies
                    .get(id)
                    .is_some_and(|cp| st.catalog.as_ref().is_none_or(|cat| !outdated(cat, id, cp)))
            };
            while let Some(w) = st.wanted.front() {
                if current(&st, w) {
                    st.wanted.pop_front();
                } else {
                    break;
                }
            }
            // A wanted item bigger than the room the pinned copies leave would be removed
            // as soon as fetched (and fetched again at the next want): failed instead,
            // tried again like any failure.
            let cap = c.cap.load(Ordering::Relaxed);
            let pinned: u64 = st
                .copies
                .iter()
                .filter(|(id, _)| st.pinned.contains(*id))
                .map(|(_, cp)| cp.size)
                .sum();
            let no_room: Vec<String> = st
                .wanted
                .iter()
                .filter(|id| {
                    !st.pinned.contains(*id)
                        && !st.copies.contains_key(*id)
                        && retry_ok(&st, id)
                        && st
                            .catalog
                            .as_ref()
                            .and_then(|cat| cat.item(id))
                            .is_some_and(|it| pinned.saturating_add(it.size) > cap)
                })
                .cloned()
                .collect();
            for id in no_room {
                let why = "no room in the cache beside the pinned items".to_owned();
                st.failed.insert(id, (why, Instant::now()));
            }
            let pick = st
                .wanted
                .iter()
                .chain(st.pinned.iter())
                .find(|id| {
                    !current(&st, id)
                        && retry_ok(&st, id)
                        // (A recording is a folder: read in place, never one file here.)
                        && st.catalog.as_ref().is_none_or(|cat| {
                            cat.item(id)
                                .is_some_and(|it| it.kind != crate::recording::KIND)
                        })
                })
                .cloned();
            pick.and_then(|id| {
                let it = st.catalog.as_ref().and_then(|cat| cat.item(&id).cloned())?;
                st.fetching = Some((id.clone(), 0, it.size));
                Some((id, it))
            })
        };
        if let Some((id, it)) = next {
            // (The ending from the library's catalog: only a plain one, `.mp4`.)
            let ext = it
                .path
                .rsplit_once('.')
                .map(|(_, e)| e)
                .filter(|e| e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
                .map(|e| format!(".{e}"))
                .unwrap_or_default();
            // Named by the id when it is one (16 hex digits), else by a hash of it: the
            // catalog is another machine's word (`../..` wrote outside
            // the cache).
            let stem = if id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
                id.clone()
            } else {
                idn_common::hex::hex(&idn_open_protocol::hash::sha256(id.as_bytes())[..8])
            };
            // (Beside an outdated copy still in use, under another name, until it is in.)
            let old_file = c.state.lock_ok().copies.get(&id).map(|cp| cp.file.clone());
            let mut file = format!("{stem}{ext}");
            if old_file.as_deref() == Some(file.as_str()) {
                file = format!("{stem}-new{ext}");
            }
            let to = c.dir.join(&file);
            let (lib, cache2) = (c.lib.clone(), cache.clone());
            drop(c);
            let r = lib.fetch(&id, &to, &mut |done, total| {
                if let Some(c) = cache2.upgrade() {
                    c.state.lock_ok().fetching = Some((id.clone(), done, total));
                }
            });
            let Some(c) = cache.upgrade() else { return };
            let mut st = c.state.lock_ok();
            st.fetching = None;
            match r {
                Ok(()) => {
                    st.failed.remove(&id);
                    st.wanted.retain(|w| w != &id);
                    if let Some(old) = old_file.filter(|o| *o != file) {
                        let _ = std::fs::remove_file(c.dir.join(old));
                    }
                    st.copies.insert(
                        id.clone(),
                        Copy {
                            file,
                            size: it.size,
                            sha256: it.sha256.clone(),
                            used: idn_common::epoch::secs(),
                        },
                    );
                    // (Merged into another item while it was copied: the kept item's.)
                    if st.alias.contains_key(&id) {
                        st.rekey(&c.dir);
                    }
                }
                Err(e) => {
                    st.failed
                        .insert(id.clone(), (e.to_string(), Instant::now()));
                }
            }
            make_room(&c.dir, c.cap.load(Ordering::Relaxed), &mut st);
            c.save(&st);
            continue;
        }
        {
            let mut st = c.state.lock_ok();
            make_room(&c.dir, c.cap.load(Ordering::Relaxed), &mut st);
            let _ = c
                .wake
                .wait_timeout(st, Duration::from_secs(5))
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Items changed: each id, and the item now (`None`: gone).
type Changed = Vec<(String, Option<super::Item>)>;

/// The catalog brought up to date, every [`CHANGES_EVERY`]: the library asked what
/// changed since the catalog's place (a few bytes when nothing did), the items that changed
/// asked for one by one; the whole catalog read when there is none yet, when many changed
/// or some were missed, or every [`CATALOG_EVERY`] while the library doesn't answer what
/// changed. A copy whose item changed (another SHA-256 or size) goes.
fn refresh(c: &Cache) {
    let (have, at, whole_at, asks, now) = {
        let mut st = c.state.lock_ok();
        let now = std::mem::take(&mut st.look_now);
        (
            st.catalog.as_ref().map(|cat| cat.version),
            st.catalog_at.filter(|_| !now),
            st.whole_at,
            st.asks,
            now,
        )
    };
    if at.is_some_and(|t| t.elapsed() < CHANGES_EVERY) {
        return;
    }
    // (Asked without the state held: the library may be slow to answer.)
    let mut update: Option<(u64, Changed)> = None;
    let mut whole = have.is_none();
    if let Some(since) = have {
        match c.lib.changes(since, Duration::ZERO) {
            Ok((ev, next, false)) if ev.len() <= CHANGES_ONE_BY_ONE => {
                // The last word on each item: gone, or as it is now. (A set's change is
                // no item's.)
                let mut last: BTreeMap<String, bool> = BTreeMap::new();
                for e in ev.iter().filter(|e| !e.kind.starts_with("set_")) {
                    last.insert(e.id.clone(), e.kind.starts_with("removed"));
                }
                let mut items = Vec::new();
                for (id, removed) in last {
                    if removed {
                        items.push((id, None));
                        continue;
                    }
                    match c.lib.item(&id) {
                        Ok(it) => items.push((id, Some(it))),
                        // (Gone again meanwhile, or the library away: read whole.)
                        Err(_) => {
                            whole = true;
                            break;
                        }
                    }
                }
                if !whole {
                    update = Some((next, items));
                }
            }
            Ok(_) => whole = true,
            // Away (no changes told): read whole now and then, and at once when asked to
            // look (`want`, `pins`).
            Err(_) => whole = now || whole_at.is_none_or(|t| t.elapsed() >= CATALOG_EVERY),
        }
    }
    let fresh = if whole { c.lib.catalog().ok() } else { None };
    let looked = fresh.is_some() || update.is_some();
    let mut st = c.state.lock_ok();
    st.catalog_at = Some(Instant::now());
    // Asked for before this look and still not in the library: missing now.
    if looked {
        st.unseen.retain(|_, at| *at > asks);
    }
    if whole {
        st.whole_at = st.catalog_at;
    }
    match (fresh, update, st.catalog.as_mut()) {
        (Some(cat), _, _) => st.catalog = Some(cat),
        (None, Some((next, items)), Some(cat)) if !items.is_empty() || next != cat.version => {
            apply_changes(cat, items);
            cat.version = next;
        }
        _ => return,
    }
    let Some(cat) = st.catalog.as_ref() else {
        return;
    };
    // (A pinned or wanted copy is kept, and used, until its new bytes are here.)
    let stale: Vec<String> = st
        .copies
        .iter()
        .filter(|(id, cp)| {
            outdated(cat, id, cp) && !st.pinned.contains(*id) && !st.wanted.contains(*id)
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in stale {
        if let Some(cp) = st.copies.remove(&id) {
            let _ = std::fs::remove_file(c.dir.join(&cp.file));
        }
    }
    st.catalog_changed(&c.dir);
    c.save(&st);
}

/// Whether copy `cp` of item `id` is no longer the item's bytes in catalog `cat`.
fn outdated(cat: &Catalog, id: &str, cp: &Copy) -> bool {
    cat.item(id).is_some_and(|it| {
        it.size != cp.size || (it.sha256.is_some() && cp.sha256.is_some() && it.sha256 != cp.sha256)
    })
}

/// Changed items taken into the catalog (kept in id order). An id merged into another
/// answers as the kept item: its own entry goes, and the kept one is brought up to date.
fn apply_changes(cat: &mut Catalog, items: Changed) {
    fn at(cat: &Catalog, id: &str) -> Result<usize, usize> {
        cat.items.binary_search_by(|i| i.id.as_str().cmp(id))
    }
    for (asked, it) in items {
        let id = it
            .as_ref()
            .map_or_else(|| asked.clone(), |it| it.id.clone());
        if id != asked
            && let Ok(i) = at(cat, &asked)
        {
            cat.items.remove(i);
        }
        match (at(cat, &id), it) {
            (Ok(i), Some(it)) => cat.items[i] = it,
            (Err(i), Some(it)) => cat.items.insert(i, it),
            (Ok(i), None) => {
                cat.items.remove(i);
            }
            (Err(_), None) => {}
        }
    }
}

/// Over the cap `cap`: unpinned, unwanted copies removed, least recently used first.
/// A pinned copy is never removed.
fn make_room(dir: &Path, cap: u64, st: &mut State) {
    let mut total: u64 = st.copies.values().map(|cp| cp.size).sum();
    if total <= cap {
        return;
    }
    let mut free: Vec<(u64, String)> = st
        .copies
        .iter()
        .filter(|(id, _)| !st.pinned.contains(*id) && !st.wanted.iter().any(|w| w == *id))
        .map(|(id, cp)| (cp.used, id.clone()))
        .collect();
    free.sort();
    for (_, id) in free {
        if total <= cap {
            break;
        }
        if let Some(cp) = st.copies.remove(&id) {
            let _ = std::fs::remove_file(dir.join(&cp.file));
            total = total.saturating_sub(cp.size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Item;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn set(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn item(id: &str, kind: &str, size: u64) -> Item {
        Item {
            id: id.into(),
            path: format!("{id}.bin"),
            kind: kind.into(),
            size,
            ..Item::default()
        }
    }

    /// A catalog of `items`, in id order as the library sends it.
    fn catalog(mut items: Vec<Item>) -> Catalog {
        items.sort_by(|a, b| a.id.cmp(&b.id));
        Catalog {
            version: 1,
            items,
            ..Catalog::default()
        }
    }

    /// A copy of `size` bytes in `dir` as file `file`, last used at `used`.
    fn copy(dir: &Path, file: &str, size: u64, used: u64) -> Copy {
        std::fs::write(dir.join(file), vec![0u8; size as usize]).unwrap();
        Copy {
            file: file.into(),
            size,
            sha256: None,
            used,
        }
    }

    /// Pins by holder: pinned while any holder pins it; set, add and remove; the same set
    /// again changes nothing; the bounds refused; an emptied holder frees its place.
    #[test]
    fn pins_are_kept_per_holder() {
        let mut st = State::default();
        let ch = st.set_pins("show", "set", &ids(&["a", "b"])).unwrap();
        assert_eq!((ch.count, ch.changed), (2, true));
        assert_eq!(ch.new, ids(&["a", "b"]));
        let ch = st.set_pins("titles", "add", &ids(&["b", "c"])).unwrap();
        assert_eq!(ch.new, ids(&["c"]), "b was pinned already");
        assert_eq!(st.pinned, set(&["a", "b", "c"]));
        // Removed by one holder, still pinned by the other.
        st.set_pins("show", "remove", &ids(&["b"])).unwrap();
        assert!(st.pinned.contains("b"));
        st.set_pins("titles", "remove", &ids(&["b"])).unwrap();
        assert!(!st.pinned.contains("b"));
        // The same list again: nothing changed.
        let ch = st.set_pins("show", "set", &ids(&["a"])).unwrap();
        assert_eq!((ch.count, ch.changed), (1, false));
        assert!(st.set_pins("show", "replace", &[]).is_err());
        // Too many for one holder.
        let many: Vec<String> = (0..=MAX_PINS).map(|i| format!("{i:016x}")).collect();
        assert!(st.set_pins("show", "set", &many).is_err());
        assert_eq!(st.pins["show"].len(), 1, "a refusal changes nothing");
        assert!(
            st.set_pins("show", "set", &many[..MAX_PINS])
                .is_ok_and(|c| c.count == MAX_PINS)
        );
        // Too many holders; one emptied makes room.
        st.set_pins("titles", "set", &[]).unwrap();
        assert!(!st.pins.contains_key("titles"));
        for h in 1..MAX_HOLDERS {
            st.set_pins(&format!("h{h}"), "set", &ids(&["z"])).unwrap();
        }
        assert!(st.set_pins("one more", "set", &ids(&["z"])).is_err());
        assert!(st.set_kinds("one more", &ids(&["font"])).is_err());
        // (Emptying an unknown holder needs no place.)
        assert!(st.set_pins("one more", "set", &[]).is_ok());
        st.set_pins("h1", "set", &[]).unwrap();
        assert!(st.set_pins("one more", "set", &ids(&["z"])).is_ok());
        assert!(st.set_pins(&"x".repeat(200), "set", &ids(&["z"])).is_err());
    }

    /// `cache.json`: pins and kinds by holder read back; a file with the one list from
    /// before reads as holder "".
    #[test]
    fn the_file_keeps_pins_by_holder_and_reads_the_old_list() {
        let dir = idn_common::testing::TempDir::new("lib-cache-file");
        let old = json!({"pinned": ["a", "b"], "copies": [
            {"id": "a", "file": "a.mp4", "size": 3, "used": 9},
            {"id": "gone", "file": "gone.mp4", "size": 3},
        ]});
        std::fs::write(dir.join("a.mp4"), b"abc").unwrap();
        let st = State::from_json(&old, &dir);
        assert_eq!(st.pins[""], set(&["a", "b"]));
        assert_eq!(st.pinned.len(), 2);
        assert_eq!(st.copies.keys().collect::<Vec<_>>(), ["a"], "its file gone");
        let mut st = st;
        st.set_pins("titles", "set", &ids(&["c"])).unwrap();
        st.set_kinds("titles", &ids(&["font"])).unwrap();
        let back = State::from_json(&st.to_json(), &dir);
        assert_eq!(back.pins, st.pins);
        assert_eq!(back.kinds, st.kinds);
        assert_eq!(back.pinned, set(&["a", "b", "c"]));
        assert_eq!(back.copies["a"].used, 9);
    }

    /// Kinds pinned: every item of the kind, and new ones as the catalog shows them.
    #[test]
    fn kinds_pin_their_items_as_they_appear() {
        let dir = idn_common::testing::TempDir::new("lib-cache-kinds");
        let mut st = State::default();
        st.set_kinds("titles", &ids(&["font"])).unwrap();
        assert!(st.pinned.is_empty(), "no catalog yet");
        st.catalog = Some(catalog(vec![
            item("00000000000000f1", "font", 10),
            item("00000000000000a1", "video", 10),
        ]));
        st.catalog_changed(&dir);
        assert_eq!(st.pinned, set(&["00000000000000f1"]));
        if let Some(cat) = st.catalog.as_mut() {
            apply_changes(
                cat,
                vec![(
                    "00000000000000f2".into(),
                    Some(item("00000000000000f2", "font", 5)),
                )],
            );
        }
        st.catalog_changed(&dir);
        assert!(st.pinned.contains("00000000000000f2"));
        assert!(!st.pinned.contains("00000000000000a1"));
        let sp = st.space(Some("titles"), 100);
        assert_eq!((sp.pinned, sp.local, sp.not_local), (2, 0, 2));
        assert!(
            st.set_kinds("titles", &ids(&["k".repeat(40).as_str()]))
                .is_err()
        );
        assert!(st.set_kinds("titles", &[]).unwrap());
        assert!(st.pinned.is_empty());
    }

    /// An id merged into another answers as the kept item: its pin, its want and its
    /// state; its copy moved to the kept item when it is the same file, else removed.
    #[test]
    fn aliases_answer_as_the_kept_item() {
        let dir = idn_common::testing::TempDir::new("lib-cache-aliases");
        let (keep, gone, other, odd) = (
            "000000000000000a",
            "000000000000000b",
            "000000000000000c",
            "000000000000000d",
        );
        let mut st = State::default();
        st.copies.insert(gone.into(), copy(&dir, "b.mp4", 4, 1));
        st.copies.insert(odd.into(), copy(&dir, "d.mp4", 9, 1));
        st.set_pins("show", "set", &ids(&[gone])).unwrap();
        st.wanted.push_back(gone.into());
        let mut k = item(keep, "video", 4);
        k.aliases = ids(&[gone, odd]);
        st.catalog = Some(catalog(vec![k, item(other, "video", 4)]));
        st.catalog_changed(&dir);
        assert_eq!(st.kept(gone), keep);
        assert_eq!(st.kept(other), other);
        assert_eq!(st.pinned, set(&[keep]));
        assert_eq!(st.wanted, [keep.to_owned()]);
        // The same file: moved, not fetched again. Another size: removed.
        assert_eq!(st.copies.keys().collect::<Vec<_>>(), [keep]);
        assert!(dir.join("b.mp4").is_file());
        assert!(!dir.join("d.mp4").exists());
        assert!(matches!(
            state_of(&dir, &st, &st.kept(gone)),
            ItemState::Local(p) if p == dir.join("b.mp4")
        ));
        // An alias that is an item again (unmerged) answers as itself.
        if let Some(cat) = st.catalog.as_mut() {
            apply_changes(cat, vec![(odd.into(), Some(item(odd, "video", 9)))]);
        }
        st.catalog_changed(&dir);
        assert_eq!(st.kept(odd), odd);
    }

    /// A merge told on the changes feed (the dropped id asked for answers with the kept
    /// item): the dropped entry goes, the kept one is updated, the order kept.
    #[test]
    fn a_merge_on_the_feed_leaves_one_entry() {
        let (keep, gone) = ("000000000000000a", "000000000000000b");
        let mut cat = catalog(vec![
            item(keep, "video", 4),
            item(gone, "video", 4),
            item("000000000000000c", "video", 1),
        ]);
        let mut k = item(keep, "video", 4);
        k.aliases = ids(&[gone]);
        k.rev = 2;
        apply_changes(&mut cat, vec![(gone.into(), Some(k))]);
        let got: Vec<&str> = cat.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(got, [keep, "000000000000000c"]);
        assert_eq!(cat.item(keep).map(|i| i.rev), Some(2));
        apply_changes(&mut cat, vec![("000000000000000c".into(), None)]);
        assert_eq!(cat.items.len(), 1);
    }

    /// States under the library's names; an id the cache knows nothing of is `not_local`
    /// at once; pinned and not in the library: `missing`.
    #[test]
    fn states_say_the_librarys_names() {
        let dir = idn_common::testing::TempDir::new("lib-cache-states");
        let mut st = State::default();
        assert_eq!(state_of(&dir, &st, "ffffffffffffffff"), ItemState::NotLocal);
        st.set_pins("show", "set", &ids(&["ffffffffffffffff"]))
            .unwrap();
        assert_eq!(state_of(&dir, &st, "ffffffffffffffff"), ItemState::Waiting);
        st.catalog = Some(catalog(Vec::new()));
        assert_eq!(state_of(&dir, &st, "ffffffffffffffff"), ItemState::Missing);
        assert_eq!(ItemState::NotLocal.to_json(), json!({"state": "not_local"}));
        assert_eq!(
            ItemState::Fetching { done: 1, total: 2 }.to_json(),
            json!({"state": "fetching", "done": 1, "total": 2})
        );
        assert_eq!(
            ItemState::Failed("away".into()).to_json(),
            json!({"state": "failed", "why": "away"})
        );
        assert_eq!(ItemState::Local(PathBuf::new()).name(), "local");
        assert_eq!(ItemState::Waiting.name(), "waiting");
    }

    /// Over the cap: unpinned copies go, least recently used first; a pinned one never,
    /// even when it alone is over. The space counts what is pinned and here.
    #[test]
    fn room_is_made_from_unpinned_copies_only() {
        let dir = idn_common::testing::TempDir::new("lib-cache-room");
        let mut st = State::default();
        st.copies.insert("p".into(), copy(&dir, "p.bin", 50, 1));
        st.copies.insert("old".into(), copy(&dir, "old.bin", 30, 2));
        st.copies.insert("new".into(), copy(&dir, "new.bin", 30, 3));
        st.set_pins("show", "set", &ids(&["p", "q"])).unwrap();
        let sp = st.space(None, 90);
        assert_eq!(
            sp,
            Space {
                pinned: 2,
                local: 1,
                not_local: 1,
                copies: 3,
                bytes_used: 110,
                cap: 90,
            }
        );
        make_room(&dir, 90, &mut st);
        assert!(!st.copies.contains_key("old") && !dir.join("old.bin").exists());
        assert!(st.copies.contains_key("new") && st.copies.contains_key("p"));
        make_room(&dir, 10, &mut st);
        assert_eq!(st.copies.keys().collect::<Vec<_>>(), ["p"]);
        assert!(dir.join("p.bin").is_file());
        assert_eq!(st.space(Some("nobody"), 10).pinned, 0);
    }
}
