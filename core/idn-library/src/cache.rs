//! A show box's local copies of library items (media library v2: IDN
//! moves the data around and provides the cache helper). Live output plays only from
//! local disk, so each program on the box says what it must keep (`pins`: item ids by
//! holder, as in-use marks are; `pin_kinds`: every item of a kind, fonts say; scheduled
//! media, what is live or about to be) and asks for others when needed (`want`), or gives a
//! list to fetch before the others, in its order (`fetch_first`). An item
//! is pinned while any holder pins it. The cache fetches them from the library (resumed,
//! checked), says each item's state under the library's names (local, fetching with
//! progress, not local, failed; and its own waiting and missing), fetches a copy again
//! when the library's item changed (its SHA-256 or size), and makes room when over its
//! cap by removing unpinned copies, least recently used first. A copy taken up without its
//! list is read against its item's SHA-256, once that is known, before it is used again.
//! An id merged into another
//! item (an alias) answers as the kept item's copy: never a second download of one file.
//! Opening never waits: [`Cache::path`] answers at once, `None` when not here. Kept in
//! `cache.json` in its folder, and what is pinned once more in `cache-pins.json`, for a
//! list that is lost.

use super::{Catalog, Library};
use idn_common::code::Refusal;
use idn_common::fsutil::{Unread, read_or_busy};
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
/// While many items change (an import), the whole catalog is read again after
/// [`CATALOG_EVERY`], or this many times as long as the last one took to come. (It was read
/// again every [`CHANGES_EVERY`], by every machine that follows the library.)
const CATALOG_REST: u32 = 10;
/// At most this many items pinned by one holder ([`Cache::pins`]).
pub const MAX_PINS: usize = 10_000;
/// At most this many holders pinning items or kinds ([`Cache::pins`],
/// [`Cache::pin_kinds`]).
pub const MAX_HOLDERS: usize = 64;
/// At most this many kinds pinned by one holder ([`Cache::pin_kinds`]).
pub const MAX_KINDS: usize = 16;
/// At most this many items in the list to fetch first ([`Cache::fetch_first`]).
pub const MAX_FIRST: usize = 1_000;
/// Why a wanted item isn't fetched when the pinned ones leave no room for it.
const NO_ROOM: &str = "no room in the cache beside the pinned items";
/// Why one isn't when the list to fetch first leaves none either.
const NO_ROOM_FIRST: &str =
    "no room in the cache beside the pinned items and those to fetch before it";
/// A holder's name: at most this many bytes.
const MAX_HOLDER_NAME: usize = 128;
/// A kind's name: at most this many bytes.
const MAX_KIND_NAME: usize = 32;
/// At most this many changed items are asked for one by one; more: the catalog read whole.
const CHANGES_ONE_BY_ONE: usize = 64;
/// How often the pinned copies' files are looked for in the cache's folder.
const PINS_LOOK_EVERY: Duration = Duration::from_secs(60);
/// A fetch or a check that failed is tried again after this long.
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// The cache's own file in its folder.
const CACHE_FILE: &str = "cache.json";
/// What is pinned, once more beside [`CACHE_FILE`]: read only when that one is lost.
const PINS_FILE: &str = "cache-pins.json";

/// Where an item stands in the cache ([`Cache::state`]); the names are the library's.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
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
    /// library: [`Cache::want`] and [`Cache::pins`] make the cache look at once), or a
    /// copy not yet checked against its item. Always for a recording: it is read in place,
    /// never copied here, so don't pin one.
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
#[non_exhaustive]
pub struct Space {
    /// Items pinned.
    pub pinned: usize,
    /// Of those, here.
    pub local: usize,
    /// Of those, not here (waiting, being fetched, failed or missing in the library; a
    /// recording pinned stays among them).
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
    /// Taken up without the list: its bytes not yet checked against the item's SHA-256.
    unchecked: bool,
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
    /// The item last asked for ([`Cache::want`]): it comes before the list below, and is the
    /// last to go for room, while there is such a list ([`State::now`]).
    now: Option<String>,
    /// What to fetch before the other wanted items, in this order: the ids as given, and by
    /// the ids the library keeps them under, each once ([`State::repin`]).
    first: Vec<String>,
    first_kept: Vec<String>,
    /// Of those, the ones there is no room for beside what comes before them
    /// ([`State::plan_first`]).
    first_out: BTreeSet<String>,
    fetching: Option<(String, u64, u64)>,
    failed: BTreeMap<String, (String, Instant)>,
    catalog: Option<Catalog>,
    /// When the library was last asked (its changes), and when the catalog was last
    /// read whole.
    catalog_at: Option<Instant>,
    whole_at: Option<Instant>,
    /// How long the last whole catalog took to come.
    whole_took: Duration,
    /// Items asked for (wanted or pinned) the catalog didn't have, by when they were
    /// asked (`asks`): `Waiting`, not `Missing`, until the library has been asked since.
    unseen: BTreeMap<String, u64>,
    asks: u64,
    /// The library to be asked at once (an item asked for the catalog doesn't have).
    look_now: bool,
    /// Whether the list couldn't be read: what is pinned isn't known then, so no copy is
    /// removed to make room, no pin changed and nothing written over it.
    unread: Unread,
}

/// The cache's list in `dir` (`None`: none yet). The error: it can't be read now.
fn read_list(dir: &Path) -> Result<Option<Value>, Refusal> {
    read_or_busy(
        &dir.join(CACHE_FILE),
        |e| idn_open_protocol::log::log(&format!("library cache: {e}")),
        |b| serde_json::from_slice(b).ok(),
    )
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
    /// The cache's list in `dir`. Copies it doesn't have (one cut short) are removed: kept,
    /// they were outside the cap for good. With no list, or a damaged one (set aside, and said),
    /// the copies there are taken up in a new one, written at once, with what was pinned from
    /// [`PINS_FILE`]. (They were all removed, and the box had no media until its library was
    /// in reach again.) So are they while the list can't be read, but it isn't written until
    /// it is ([`State::look_again`]).
    fn open(dir: &Path) -> io::Result<State> {
        let (v, unread) = Unread::start(read_list(dir));
        if v.is_null() {
            let copies = copies_in(dir)?;
            let mut st = State {
                copies,
                unread,
                ..State::default()
            };
            st.pins_again(dir);
            let pinned = !(st.pins.is_empty() && st.kinds.is_empty());
            if pinned || !st.first.is_empty() || !st.copies.is_empty() {
                idn_open_protocol::log::log(&format!(
                    "library cache: {}: no list of its copies: the {} there taken up again ({})",
                    dir.display(),
                    st.copies.len(),
                    if pinned {
                        "what is pinned is known"
                    } else {
                        "what is pinned isn't known until it is said again"
                    }
                ));
                st.save(dir);
            }
            return Ok(st);
        }
        let st = State::from_json(&v, dir);
        // (Only its own: an item id and an ending, or a partial copy.)
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let ours = is_id(name.split('.').next().unwrap_or(""));
                let known = st.copies.values().any(|c| c.file == name);
                if ours && !known && e.file_type().is_ok_and(|t| t.is_file()) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        Ok(st)
    }

    /// What is pinned, and the list to fetch first, as [`PINS_FILE`] in `dir` has it, with the list lost (one that can't be
    /// read either: nothing, and said).
    fn pins_again(&mut self, dir: &Path) {
        match idn_common::fsutil::load_json::<Value>(&dir.join(PINS_FILE)) {
            Ok(Some(v)) => {
                self.pins = by_holder(&v["pins"], MAX_PINS);
                self.kinds = by_holder(&v["kinds"], MAX_KINDS);
                self.first = in_order(&v["first"]);
                self.repin();
            }
            Ok(None) => {}
            Err(e) => idn_open_protocol::log::log(&format!("library cache: {e}")),
        }
    }

    /// Before a change of the pins or of what to fetch first: the list read again if it couldn't be, refused while it
    /// can't be.
    fn list_known(&mut self, dir: &Path) -> Result<(), Refusal> {
        let kept = self.unread.again(|| read_list(dir))?;
        self.join(kept, dir);
        Ok(())
    }

    /// The list read again now and then, if it couldn't be.
    fn look_again(&mut self, dir: &Path) {
        let kept = self.unread.look(|| read_list(dir));
        self.join(kept, dir);
    }

    /// What the list says, read only now, taken into this: the pins, and of the copies here
    /// what was known of them.
    fn join(&mut self, list: Option<Value>, dir: &Path) {
        let Some(list) = list else { return };
        let kept = State::from_json(&list, dir);
        self.pins = kept.pins;
        self.kinds = kept.kinds;
        self.first = kept.first;
        for (id, copy) in kept.copies {
            let here = self
                .copies
                .iter()
                .find(|(_, c)| c.unchecked && c.file == copy.file)
                .map(|(id, _)| id.clone());
            if let Some(here) = here {
                self.copies.remove(&here);
                self.copies.insert(id, copy);
            }
        }
        self.repin();
        self.save(dir);
    }

    /// The list written in `dir`, and what is pinned beside it (an error said in the log; a
    /// file that is as it was isn't written); not while the list there can't be read.
    fn save(&self, dir: &Path) {
        if self.unread.is() {
            return;
        }
        let pins = json!({"pins": self.pins, "kinds": self.kinds, "first": self.first});
        for (file, v) in [(CACHE_FILE, self.to_json()), (PINS_FILE, pins)] {
            if let Err(e) =
                idn_common::fsutil::write_private(&dir.join(file), v.to_string().as_bytes())
            {
                idn_open_protocol::log::log(&format!("library cache: saving {file}: {e}"));
            }
        }
    }

    /// As kept in `cache.json`.
    fn to_json(&self) -> Value {
        json!({
            "pins": self.pins,
            "kinds": self.kinds,
            "first": self.first,
            "copies": self.copies.iter().map(|(id, c)| json!({"id": id, "file": c.file,
                "size": c.size, "sha256": c.sha256, "used": c.used,
                "unchecked": c.unchecked})).collect::<Vec<_>>(),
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
                        unchecked: c["unchecked"].as_bool().unwrap_or(false),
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
        st.first = in_order(&v["first"]);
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

    /// The copy of item `id` let go of when its file is gone from `dir`, and wanted again:
    /// whether it was. Not while the cache's own list isn't there or can't be read (its disk
    /// away: every copy would look gone).
    fn gone(&mut self, dir: &Path, id: &str) -> bool {
        let gone = |f: &str| matches!(dir.join(f).try_exists(), Ok(false));
        let lost = self.copies.get(id).is_some_and(|c| gone(&c.file));
        if !lost || self.unread.is() || !dir.join(CACHE_FILE).is_file() {
            return false;
        }
        self.copies.remove(id);
        if !self.wanted.iter().any(|w| w == id) {
            self.wanted.push_back(id.to_owned());
        }
        self.asked([&id.to_owned()]);
        true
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

    /// The pinned items, and those to fetch first, worked out again (the pins, the kinds,
    /// the list or the catalog changed).
    fn repin(&mut self) {
        self.pinned = self.pinned_by(None);
        let mut seen = BTreeSet::new();
        self.first_kept = self
            .first
            .iter()
            .map(|id| self.kept(id))
            .filter(|id| seen.insert(id.clone()))
            .collect();
        self.first_out.clear();
    }

    /// The items to fetch before the other wanted ones, in this order (replacing the last
    /// list): those of them the catalog doesn't have, and whether the list changed.
    fn set_first(&mut self, ids: &[String]) -> Result<(Vec<String>, bool), String> {
        let mut seen = BTreeSet::new();
        let now: Vec<String> = ids
            .iter()
            .filter(|id| !id.is_empty() && seen.insert(id.as_str()))
            .cloned()
            .collect();
        if now.len() > MAX_FIRST {
            return Err(format!("at most {MAX_FIRST} items to fetch first"));
        }
        let unknown: Vec<String> = match &self.catalog {
            Some(cat) => now
                .iter()
                .filter(|id| cat.item(&self.kept(id)).is_none())
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        let changed = self.first != now;
        if changed {
            self.first = now;
            self.repin();
            self.room_again();
        }
        Ok((unknown, changed))
    }

    /// Item `id` (the id it is kept under) asked for now: wanted if it isn't here, and before
    /// the list to fetch first.
    fn want(&mut self, id: String) {
        if self.now.as_ref() != Some(&id) {
            self.now = Some(id.clone());
            self.room_again();
        }
        if !self.copies.contains_key(&id) && !self.wanted.contains(&id) {
            self.asked([&id]);
            self.wanted.push_back(id);
        }
    }

    /// The item last asked for, while there is a list to fetch first (without one the wanted
    /// items are fetched in the order they were asked for, and copies go by their last use).
    fn now(&self) -> Option<&String> {
        self.now.as_ref().filter(|_| !self.first_kept.is_empty())
    }

    /// Items not fetched for want of room beside the list to fetch first may be tried at once:
    /// the list, or the item asked for now, changed.
    fn room_again(&mut self) {
        self.failed.retain(|_, (why, _)| why != NO_ROOM_FIRST);
    }

    /// Which items of the list to fetch first there is no room for in `cap` bytes: each, in
    /// the list's order, has the room left by the pinned copies, the item asked for now and
    /// those before it in the list, so the list's end gives way first.
    fn plan_first(&mut self, cap: u64) {
        let listed: BTreeSet<&String> = self.first_kept.iter().collect();
        let now = self.now();
        // (Copies that aren't removed for the list's sake.)
        let mut taken: u64 = self
            .copies
            .iter()
            .filter(|(id, _)| {
                self.pinned.contains(*id)
                    || now == Some(*id)
                    || (self.wanted.contains(*id) && !listed.contains(*id))
            })
            .map(|(_, cp)| cp.size)
            .sum();
        let mut out = BTreeSet::new();
        for id in &self.first_kept {
            if self.pinned.contains(id) || now == Some(id) {
                continue;
            }
            let copy = self.copies.get(id).map(|cp| cp.size);
            let item = self
                .catalog
                .as_ref()
                .and_then(|cat| cat.item(id))
                .filter(|it| it.kind != crate::recording::KIND)
                .map(|it| it.size);
            // (An outdated copy counts as the bigger of the two until the new one is here.)
            let Some(size) = copy.max(item) else { continue };
            if taken.saturating_add(size) > cap {
                out.insert(id.clone());
            } else {
                taken += size;
            }
        }
        self.first_out = out;
    }

    /// The items whose copies may go for room, the first to go first: unpinned, unwanted ones,
    /// least recently used first; then those of the list to fetch first, from its end (before
    /// the others, the ones [`plan_first`](Self::plan_first) has no room for); the item asked
    /// for now, while there is such a list, last.
    fn going(&self) -> Vec<String> {
        let now = self.now();
        let listed: BTreeSet<&String> = self.first_kept.iter().collect();
        let mut free: Vec<(u64, &String)> = self
            .copies
            .iter()
            .filter(|(id, _)| {
                !self.pinned.contains(*id)
                    && !self.wanted.contains(*id)
                    && !listed.contains(*id)
                    && now != Some(*id)
            })
            .map(|(id, cp)| (cp.used, id))
            .collect();
        free.sort();
        let mut out: Vec<String> = free.into_iter().map(|(_, id)| id.clone()).collect();
        for no_room in [true, false] {
            let of_list = self.first_kept.iter().rev().filter(|id| {
                self.first_out.contains(*id) == no_room
                    && !self.pinned.contains(*id)
                    && now != Some(*id)
            });
            out.extend(of_list.cloned());
        }
        let last = now.filter(|id| !self.pinned.contains(*id) && !self.wanted.contains(*id));
        out.extend(last.cloned());
        out
    }

    /// Whether item `id` may be tried: it didn't fail a moment ago.
    fn retry_ok(&self, id: &str) -> bool {
        self.failed
            .get(id)
            .is_none_or(|(_, at)| at.elapsed() >= RETRY_AFTER)
    }

    /// Whether item `id` has a copy here that is current (one outdated is fetched again).
    fn current(&self, id: &str) -> bool {
        self.copies.get(id).is_some_and(|cp| {
            self.check_against(id, cp).is_none()
                && self
                    .catalog
                    .as_ref()
                    .is_none_or(|cat| !outdated(cat, id, cp))
        })
    }

    /// The next item to fetch, missing here and in the library: the one asked for now, then
    /// the list to fetch first, then the other wanted ones, then the pinned. `cap`: the
    /// cache's size cap.
    fn next_fetch(&mut self, cap: u64) -> Option<String> {
        while self.wanted.front().is_some_and(|w| self.current(w)) {
            self.wanted.pop_front();
        }
        self.plan_first(cap);
        // A wanted item bigger than the room the pinned copies leave would be removed as soon
        // as fetched (and fetched again at the next want): failed instead, tried again like
        // any failure. So is one, but the item asked for now, that the copies of the list to
        // fetch first leave no room for.
        let size_of = |keep: &dyn Fn(&String) -> bool| -> u64 {
            let here = self.copies.iter().filter(|(id, _)| keep(id));
            here.map(|(_, cp)| cp.size).sum()
        };
        let now = self.now();
        let listed: BTreeSet<&String> = self.first_kept.iter().collect();
        let pinned = size_of(&|id| self.pinned.contains(id));
        let before =
            size_of(&|id| self.pinned.contains(id) || now == Some(id) || listed.contains(id));
        let no_room: Vec<(String, &'static str)> = self
            .wanted
            .iter()
            .filter(|id| {
                !self.pinned.contains(*id) && !self.copies.contains_key(*id) && self.retry_ok(id)
            })
            .filter_map(|id| {
                let size = self.catalog.as_ref()?.item(id)?.size;
                if pinned.saturating_add(size) > cap {
                    Some((id.clone(), NO_ROOM))
                } else if !listed.is_empty()
                    && now != Some(id)
                    && before.saturating_add(size) > cap
                    && (!listed.contains(id) || self.first_out.contains(id))
                {
                    Some((id.clone(), NO_ROOM_FIRST))
                } else {
                    None
                }
            })
            .collect();
        for (id, why) in no_room {
            self.failed.insert(id, (why.to_owned(), Instant::now()));
        }
        self.now()
            .filter(|id| self.wanted.contains(*id))
            .into_iter()
            .chain(
                self.first_kept
                    .iter()
                    .filter(|id| !self.first_out.contains(*id)),
            )
            .chain(self.wanted.iter())
            .chain(self.pinned.iter())
            .find(|id| {
                !self.current(id)
                    && self.retry_ok(id)
                    // (A recording is a folder: read in place, never one file here.)
                    && self.catalog.as_ref().is_none_or(|cat| {
                        cat.item(id)
                            .is_some_and(|it| it.kind != crate::recording::KIND)
                    })
            })
            .cloned()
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
        self.now = self.now.take().map(|id| self.kept(&id));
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

    /// The SHA-256 copy `cp` of item `id` is to be read against before it is used: the
    /// item's, when the copy is unchecked and the catalog knows it.
    fn check_against(&self, id: &str, cp: &Copy) -> Option<&str> {
        if !cp.unchecked {
            return None;
        }
        self.catalog.as_ref()?.item(id)?.sha256.as_deref()
    }

    /// The next copy to read against its item: wanted ones first, then those to fetch first,
    /// then pinned, then the rest; one that couldn't be read waits as a failed fetch does. Its id, file and the
    /// SHA-256 it should have.
    fn next_check(&self) -> Option<(String, String, String)> {
        self.wanted
            .iter()
            .chain(self.first_kept.iter())
            .chain(self.pinned.iter())
            .chain(self.copies.keys())
            .filter(|id| self.retry_ok(id))
            .find_map(|id| {
                let cp = self.copies.get(id)?;
                let sha = self.check_against(id, cp)?;
                Some((id.clone(), cp.file.clone(), sha.to_owned()))
            })
    }

    /// Copy `file` of item `id` was read and should have had SHA-256 `want`: kept as
    /// checked when it has, removed when not (then fetched again like any item missing
    /// here), and left unchecked when it couldn't be read.
    fn checked(&mut self, dir: &Path, id: &str, file: &str, want: &str, read: io::Result<String>) {
        let Some(cp) = self.copies.get_mut(id).filter(|cp| cp.file == file) else {
            return;
        };
        match read {
            Ok(got) if got == want => {
                cp.unchecked = false;
                cp.sha256 = Some(got);
                self.failed.remove(id);
            }
            Ok(_) => {
                idn_open_protocol::log::log(&format!(
                    "library cache: {file}: not the item's bytes: removed"
                ));
                let _ = std::fs::remove_file(dir.join(file));
                self.copies.remove(id);
                self.failed.remove(id);
            }
            Err(e) => {
                self.failed
                    .insert(id.to_owned(), (e.to_string(), Instant::now()));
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

/// Whether `s` is an item's id (16 hex digits), as copies are named by.
fn is_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The copies in `dir` by their files alone: each its item's by its name (`ID.EXT`, or
/// `ID-new.EXT` for one fetched beside an older), its SHA-256 not known, last used when it was
/// written. Of two of one item the newer; the other, and partial copies, removed.
fn copies_in(dir: &Path) -> io::Result<BTreeMap<String, Copy>> {
    Ok(take_up(dir, std::fs::read_dir(dir)?))
}

/// [`copies_in`] of the entries `entries` of `dir`; one that can't be looked at is passed
/// over, and said.
fn take_up(
    dir: &Path,
    entries: impl Iterator<Item = io::Result<std::fs::DirEntry>>,
) -> BTreeMap<String, Copy> {
    let mut out: BTreeMap<String, Copy> = BTreeMap::new();
    for e in entries {
        let (e, m) = match e.and_then(|e| e.metadata().map(|m| (e, m))) {
            Ok(x) => x,
            Err(err) => {
                idn_open_protocol::log::log(&format!(
                    "library cache: {}: an entry passed over: {err}",
                    dir.display()
                ));
                continue;
            }
        };
        let file = e.file_name().to_string_lossy().into_owned();
        let stem = file.split('.').next().unwrap_or("");
        let id = stem.strip_suffix("-new").unwrap_or(stem).to_owned();
        if !is_id(&id) || !m.is_file() {
            continue;
        }
        if file.ends_with(".part") || file.ends_with(".version") {
            let _ = std::fs::remove_file(e.path());
            continue;
        }
        let one = Copy {
            file,
            size: m.len(),
            sha256: None,
            used: crate::index::mtime_of(&m),
            unchecked: true,
        };
        let older = match out.remove(&id) {
            Some(had) if had.used > one.used => {
                let older = one.file;
                out.insert(id, had);
                Some(older)
            }
            had => {
                out.insert(id, one);
                had.map(|c| c.file)
            }
        };
        if let Some(older) = older {
            let _ = std::fs::remove_file(dir.join(older));
        }
    }
    out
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

/// The ids in JSON list `v` in their order, each once (empty ones left out), at most
/// [`MAX_FIRST`].
fn in_order(v: &Value) -> Vec<String> {
    let mut seen = BTreeSet::new();
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty() && seen.insert(*s))
        .take(MAX_FIRST)
        .map(str::to_owned)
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
        if !fetching {
            idn_common::worker::join_taken(&self.worker);
        }
    }
}

impl Cache {
    /// The cache in `dir` (made if missing) of at most `cap` bytes, fetching from `lib`;
    /// the copies already there kept.
    pub fn open(dir: &Path, cap: u64, lib: Arc<Library>) -> io::Result<Arc<Cache>> {
        std::fs::create_dir_all(dir)?;
        let st = State::open(dir)?;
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
        st.save(&self.dir);
    }

    /// The items this box must keep, as holder "" (replacing its set before): fetched if
    /// missing, never removed to make room. [`pins`](Self::pins) with `set`: its count, and
    /// refused as it is.
    pub fn pin(&self, ids: &[String]) -> Result<usize, Refusal> {
        self.pins("", "set", ids)
    }

    /// Holder `holder`'s pins (a program, a show): `how` is `set` (the whole list,
    /// replacing its last; the same list again changes nothing), `add` or `remove`. An
    /// item is pinned while any holder pins it: fetched if missing, never removed to make
    /// room. An id merged into another pins the kept item. Its count of pins; refused
    /// beyond [`MAX_PINS`] for one holder or [`MAX_HOLDERS`] holders (an empty list frees
    /// the holder's place), and (`busy`) while the cache's list can't be read.
    pub fn pins(&self, holder: &str, how: &str, ids: &[String]) -> Result<usize, Refusal> {
        let mut st = self.state.lock_ok();
        st.list_known(&self.dir)?;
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
    /// later too. Refused beyond [`MAX_KINDS`] kinds or [`MAX_HOLDERS`] holders,
    /// and as [`pins`](Self::pins).
    pub fn pin_kinds(&self, holder: &str, kinds: &[String]) -> Result<(), Refusal> {
        let mut st = self.state.lock_ok();
        st.list_known(&self.dir)?;
        if st.set_kinds(holder, kinds)? {
            self.save(&st);
            self.wake.notify_all();
        }
        Ok(())
    }

    /// The items to fetch before the other wanted ones and the pinned, in this order (those of
    /// the next service, say), replacing the whole list set before; an empty one clears it.
    /// Only the item asked for last ([`want`](Self::want)) comes before them. One already here,
    /// or not in the library, is passed over; the answer is those the library doesn't have, as
    /// far as the cache knows (none before it has read the library's catalog): they stay in the
    /// list, are looked for at once, and are fetched if they appear. Still one fetch at a time,
    /// and one under way isn't cut short.
    ///
    /// They aren't pinned: when space is short other unpinned copies go first, then the list's
    /// from its end, and what there is no room for beside the items before it isn't fetched
    /// ([`Failed`](ItemState::Failed), saying so). The list is kept with the pins, over a
    /// restart too. Refused beyond [`MAX_FIRST`] items, and as [`pins`](Self::pins).
    pub fn fetch_first(&self, ids: &[String]) -> Result<Vec<String>, Refusal> {
        let mut st = self.state.lock_ok();
        st.list_known(&self.dir)?;
        let (unknown, changed) = st.set_first(ids)?;
        if changed {
            let missing: Vec<String> = unknown.iter().map(|id| st.kept(id)).collect();
            st.asked(&missing);
            self.save(&st);
            self.wake.notify_all();
        }
        Ok(unknown)
    }

    /// The list of [`fetch_first`](Self::fetch_first), in its order, and where each item
    /// stands.
    pub fn fetch_first_states(&self) -> Vec<(String, ItemState)> {
        let st = self.state.lock_ok();
        st.first
            .iter()
            .map(|id| (id.clone(), state_of(&self.dir, &st, &st.kept(id))))
            .collect()
    }

    /// Item `id` wanted now (not pinned): fetched before the pinned ones still missing, after
    /// those wanted before it (with a list of [`fetch_first`](Self::fetch_first): the item
    /// wanted last before that list, the others after it), then kept while there is room. One the cache hasn't seen in the library yet (just
    /// added) is looked for at once, `Waiting` meanwhile. Never waits for the copy: see
    /// [`state`](Self::state) and [`path`](Self::path).
    pub fn want(&self, id: &str) {
        let mut st = self.state.lock_ok();
        let id = st.kept(id);
        st.want(id);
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
    /// once: `None` when not here (nothing fetched: [`want`](Self::want) asks for it) or
    /// not yet checked against the item. One whose file is gone (removed by someone) is no
    /// longer here, and wanted again.
    pub fn path(&self, id: &str) -> Option<PathBuf> {
        let mut st = self.state.lock_ok();
        let id = st.kept(id);
        let cp = st.copies.get(&id)?;
        if st.check_against(&id, cp).is_some() {
            return None;
        }
        let c = st.copies.get_mut(&id)?;
        c.used = idn_common::epoch::secs();
        let p = self.dir.join(&c.file);
        if p.is_file() {
            return Some(p);
        }
        if st.gone(&self.dir, &id) {
            st.want(id);
            self.save(&st);
            self.wake.notify_all();
        }
        None
    }

    /// Where item `id` stands (at once; an id the cache knows nothing of: `NotLocal`).
    pub fn state(&self, id: &str) -> ItemState {
        let st = self.state.lock_ok();
        state_of(&self.dir, &st, &st.kept(id))
    }

    /// Every pinned, wanted or kept item, and those to fetch first, and where each stands
    /// (each id a holder pinned or the list has as given, an alias too).
    pub fn states(&self) -> BTreeMap<String, ItemState> {
        let st = self.state.lock_ok();
        let ids: BTreeSet<&String> = st
            .pinned
            .iter()
            .chain(st.pins.values().flatten())
            .chain(st.first.iter())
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
    let copy = st.copies.get(id);
    if let Some(c) = copy.filter(|c| st.check_against(id, c).is_none()) {
        return ItemState::Local(dir.join(&c.file));
    }
    if let Some((e, _)) = st.failed.get(id) {
        return ItemState::Failed(e.clone());
    }
    let wanted = st.pinned.contains(id) || st.wanted.iter().any(|w| w == id);
    let asked = wanted || st.first_kept.iter().any(|f| f == id);
    // (A copy still to be checked waits its turn, asked for or not.)
    if copy.is_some() {
        return ItemState::Waiting;
    }
    if !asked {
        return ItemState::NotLocal;
    }
    if !wanted && st.first_out.contains(id) {
        return ItemState::Failed(NO_ROOM_FIRST.to_owned());
    }
    match &st.catalog {
        Some(c) if c.item(id).is_none() && !st.unseen.contains_key(id) => ItemState::Missing,
        _ => ItemState::Waiting,
    }
}

/// The cache's work: the catalog read now and then, stale copies dropped, the next item
/// fetched ([`State::next_fetch`]), room made.
fn work(cache: std::sync::Weak<Cache>, stop: Arc<AtomicBool>) {
    let mut pins_looked = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let Some(c) = cache.upgrade() else { return };
        c.state.lock_ok().look_again(&c.dir);
        // (A copy to be kept whose file someone removed was said to be here until it was to be
        // played.)
        if pins_looked.elapsed() >= PINS_LOOK_EVERY {
            pins_looked = Instant::now();
            let mut st = c.state.lock_ok();
            let keep: Vec<String> = st
                .pinned
                .iter()
                .chain(st.first_kept.iter())
                .filter(|id| st.copies.contains_key(*id))
                .cloned()
                .collect();
            let gone = keep.iter().filter(|id| st.gone(&c.dir, id)).count();
            if gone > 0 {
                c.save(&st);
            }
        }
        // The library's changes followed (the catalog read whole only at first, when
        // many changed or some were missed, or now and then while it doesn't answer).
        refresh(&c);
        // A copy taken up without its list: read against its item before anything else
        // (the state not held meanwhile; a big file takes a while).
        let check = c.state.lock_ok().next_check();
        if let Some((id, file, want)) = check {
            let path = c.dir.join(&file);
            drop(c);
            let read = crate::index::sha256_of_until(&path, 0, &stop);
            let Some(c) = cache.upgrade() else { return };
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let mut st = c.state.lock_ok();
            st.checked(&c.dir, &id, &file, &want, read);
            c.save(&st);
            continue;
        }
        // The next to fetch.
        let next = {
            let mut st = c.state.lock_ok();
            let pick = st.next_fetch(c.cap.load(Ordering::Relaxed));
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
                            unchecked: false,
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
/// or some were missed (at once when an item is asked for that it doesn't have, else after a
/// rest, [`whole_rest`]), or every [`CATALOG_EVERY`] while the library doesn't answer what
/// changed. A copy whose item changed (another SHA-256 or size) goes.
fn refresh(c: &Cache) {
    let (have, at, whole_at, whole_took, asks, now) = {
        let mut st = c.state.lock_ok();
        let now = std::mem::take(&mut st.look_now);
        (
            st.catalog.as_ref().map(|cat| cat.version),
            st.catalog_at.filter(|_| !now),
            st.whole_at,
            st.whole_took,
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
            // (Another index there, its feed begun anew: read at once.)
            Ok((_, next, _)) => {
                whole = now
                    || next < since
                    || whole_at.is_none_or(|t| t.elapsed() >= whole_rest(whole_took));
            }
            // Away (no changes told): read whole now and then, and at once when asked to
            // look (`want`, `pins`).
            Err(_) => whole = now || whole_at.is_none_or(|t| t.elapsed() >= CATALOG_EVERY),
        }
    }
    let began = Instant::now();
    let fresh = if whole { c.lib.catalog().ok() } else { None };
    let took = began.elapsed();
    let looked = fresh.is_some() || update.is_some();
    let mut st = c.state.lock_ok();
    st.catalog_at = Some(Instant::now());
    // Asked for before this look and still not in the library: missing now.
    if looked {
        st.unseen.retain(|_, at| *at > asks);
    }
    if whole {
        (st.whole_at, st.whole_took) = (st.catalog_at, took);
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
    // (A copy pinned, wanted or to fetch first is kept, and used, until its new bytes are here.)
    let stale: Vec<String> = st
        .copies
        .iter()
        .filter(|(id, cp)| {
            outdated(cat, id, cp)
                && !st.unread.is()
                && !st.pinned.contains(*id)
                && !st.wanted.contains(*id)
                && !st.first_kept.contains(*id)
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

/// How long after a whole catalog that took `took` to come the next is read while many items
/// change.
fn whole_rest(took: Duration) -> Duration {
    CATALOG_EVERY.max(took * CATALOG_REST)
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

/// Over the cap `cap`: copies removed in the order of [`State::going`] until it holds.
/// A pinned copy is never removed (nor any while what is pinned isn't known).
fn make_room(dir: &Path, cap: u64, st: &mut State) {
    let mut total: u64 = st.copies.values().map(|cp| cp.size).sum();
    if total <= cap || st.unread.is() {
        return;
    }
    st.plan_first(cap);
    for id in st.going() {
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
mod tests;
