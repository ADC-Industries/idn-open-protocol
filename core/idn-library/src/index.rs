//! The library's index (media library v2, idn-extensions.md §E.12.11, 2026-11-22): every
//! item's lasting id, its place in the folder and its SHA-256; the changes as they happen
//! (so a program that was away catches up from where it was); the items programs hold in
//! use (they can't be deleted); and the trash. Kept in `.library/` ([`INDEX_FILE`]).
//!
//! An item keeps its id when it is renamed or moved: a file that appears where one went
//! away, with the same size and time (a move keeps both), or the same SHA-256 once known,
//! is that item. Also when it comes back after a look found it gone (moved away by hand
//! and back, a sync tool's or an editor's save by rename): an item removed that way is
//! kept aside for [`GONE_KEPT_S`], and a file that appears meanwhile with its size and
//! time (at its old path first), or later its SHA-256, is that item again. Ids are 16 hex
//! digits, random.
//!
//! Written as a snapshot ([`INDEX_FILE`]) and a journal of changes beside it
//! ([`journal::JOURNAL_FILE`]), both CBOR records ([`cbor`]): a change writes a record, not
//! the whole index; the journal is folded into the snapshot now and then. Beside items: sets ([`Set`]), aliases (an id merged
//! into another answers as that one), and each item's kind, attachments, programs' data and
//! revision.

pub(crate) mod cbor;
mod journal;
mod set_map;
mod shared;

pub use journal::{JOURNAL_FILE, OLD_JOURNAL_FILE};
pub(crate) use set_map::{Sets, Touch};
pub use shared::{LOCK_STALE, LOCK_WAIT};

use super::META_DIR;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// The index's file in the library's [`META_DIR`].
pub const INDEX_FILE: &str = "index.cbor";
/// Where an index was kept as JSON (read once, then kept beside as `index.json.old`).
pub const OLD_INDEX_FILE: &str = "index.json";
/// The trash folder in [`META_DIR`]: a deleted item's file, under its id.
pub const TRASH_DIR: &str = "trash";
/// Changes kept for catching up (an older place answers `missed`).
pub const CHANGES_KEPT: usize = 1000;
/// How long an item whose file went away is kept aside, to be that item again when its
/// file comes back (seconds; [`Index::set_gone_kept_s`]).
pub const GONE_KEPT_S: u64 = 24 * 3600;
/// At most this many items kept aside so (the oldest let go first).
pub const GONE_KEPT_MAX: usize = 10_000;
/// How long a deleted item stays in the trash, unless the library says otherwise
/// ([`Index::set_trash_days`], 1–365).
pub const TRASH_DAYS: u64 = 30;
/// The sync's size limit, unless the library says otherwise (MB, 1 MB = 1 MiB;
/// [`Index::set_sync_max_mb`]): a file bigger than this isn't copied to other campuses
/// on its own ([`crate::sync`]).
pub const SYNC_MAX_MB: u64 = 1024;
/// The largest size limit the sync takes (1 TB); 0 is none.
pub const SYNC_MAX_MB_MOST: u64 = 1 << 20;

/// One item as the index keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Entry {
    /// Its lasting id (16 hex digits).
    pub id: String,
    /// Its path in the library, `/` between folders.
    pub path: String,
    /// Bytes.
    pub size: u64,
    /// When the file last changed, Unix seconds.
    pub mtime: u64,
    /// Its SHA-256 (64 hex digits), once worked out (big files take a while; in the
    /// background).
    pub sha256: Option<String>,
    /// When it came into the library, Unix seconds.
    pub added: u64,
    /// What people call it ("": its file's name without the ending; [`Index::set_info`]).
    pub title: String,
    /// Words to find it by ("intro", "Christmas").
    pub tags: Vec<String>,
    /// What it is: `video`, `picture`, `sound`, `font`, `document`, `subtitle`, `package`
    /// or `other` (by its file's ending when it came in, unless given).
    pub kind: String,
    /// The item this one goes with (a video's subtitles), if any: it follows that item
    /// (sets, pins, backup, delete and restore), with its `role` there (`subtitle`).
    pub attached_to: Option<String>,
    pub role: String,
    /// Programs' own data on it, by holder: JSON text, at most [`MAX_DATA`] bytes each.
    pub data: BTreeMap<String, String>,
    /// Goes up with every change to the item told on the changes feed: a change made
    /// against an older one was made without seeing the newer.
    pub rev: u64,
    /// A font's names, read from its file.
    pub font: Option<FontNames>,
    /// When it was last used (fetched or played from the library), Unix seconds; 0 not
    /// known.
    pub used: u64,
    /// Its file isn't here (yet): an item another campus shares whose bytes haven't
    /// arrived, or one let go of to make room (on-demand). Its size and SHA-256 are the
    /// file's as it is elsewhere; a look at the folder leaves it be.
    pub away: bool,
}

/// A font's names as its file gives them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FontNames {
    /// "Open Sans".
    pub family: String,
    /// "Bold Italic".
    pub style: String,
    /// 100–900 (400 regular, 700 bold).
    pub weight: u16,
}

/// A set: a named, ordered list of items, in a tree of sets (one parent each). No file is
/// copied or moved by being in a set; an item may be in any number.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Set {
    /// Its lasting id (16 hex digits).
    pub id: String,
    pub name: String,
    /// Its parent set; `None`: top level.
    pub parent: Option<String>,
    /// The holder that owns it (`show-app`): only a caller giving that holder, or an
    /// administrator, changes it. `None`: anyone allowed.
    pub holder: Option<String>,
    /// Its items, in order (an id in the trash kept, not listed; an alias listed as the
    /// item it is now).
    pub items: Vec<String>,
    /// Its child sets, in order.
    pub children: Vec<String>,
    /// Who may see and change it (a top-level set's; its children follow it). `None`:
    /// everyone who may use the library sees it, whoever may upload changes it.
    pub rights: Option<Rights>,
    /// Goes up with every change to it.
    pub rev: u64,
    /// What it holds beside media items, by id: a program's presentations, playlists and
    /// the like ([`SetEntry`]).
    pub entries: BTreeMap<String, SetEntry>,
    /// Its folders, by id ([`SetFolder`]): they belong to it and are not sets.
    pub folders: BTreeMap<String, SetFolder>,
    /// One ordered list per folder ("" the set's top): the ids of its entries, folders
    /// and media items, each in exactly one list ([`Set::settle`]). `items` is the media
    /// items in this order, each folder walked where it stands.
    pub layout: BTreeMap<String, Vec<String>>,
    /// When the layout last changed (Unix ms; 0 never): the newest of `placed`, `ordered`
    /// and the folders' `changed`.
    pub layout_at: u64,
    /// Who made that change: `{"holder"?, "user"?}` at this site, `{"campus"}` from
    /// another.
    pub layout_by: Option<Value>,
    /// When each entry, folder and media item was last put in the list it is in (Unix
    /// ms), by id ([`Set::placed_at`]); one not known: `layout_at` ([`Set::settle`]).
    pub placed: BTreeMap<String, u64>,
    /// When each list's order was last given (Unix ms), by folder ("" the top)
    /// ([`Set::ordered_at`]); one not known: `layout_at`.
    pub ordered: BTreeMap<String, u64>,
}

/// An entry in a set: a program's own thing (a presentation, a playlist), with a name,
/// the program's word for what it is, its content as a library item (optional) and a
/// small block of the program's JSON (optional). The library never reads `kind` or `data`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SetEntry {
    /// Its lasting id (16 hex digits).
    pub id: String,
    /// What it is, in the program's words: 1 to [`MAX_SET_ENTRY_KIND`] of `a-z`, `0-9`
    /// and `-` (`presentation`).
    pub kind: String,
    /// 1 to [`MAX_SET_ENTRY_NAME`] characters.
    pub name: String,
    /// The library item that is its content.
    pub item: Option<String>,
    /// The program's own JSON (the limits of programs' data on an item: [`MAX_DATA`]
    /// bytes, [`MAX_DATA_DEPTH`] deep).
    pub data: Option<Value>,
    /// Goes up with every change to it.
    pub rev: u64,
    /// The entry this one was changed beside at the same time (two campuses): both kept
    /// until either changes or goes.
    pub conflict_of: Option<String>,
    /// Of such a second: the campus (its sync id) whose change made it, when known.
    pub conflict_by: Option<String>,
    /// When a choice between it and the entry kept beside it last settled it (Unix ms; 0
    /// never): of two choices, the newer holds.
    pub chosen_at: u64,
    /// When it was last made or changed (Unix ms, by the clock of the campus that did it;
    /// 0 not known). Merges and choices keep it as it was.
    pub changed: u64,
}

/// A folder in a set: a name, the folder it is in (`None`: the set's top), and a small
/// block of the program's JSON (optional).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SetFolder {
    /// Its lasting id (16 hex digits).
    pub id: String,
    /// 1 to [`MAX_SET_ENTRY_NAME`] characters.
    pub name: String,
    pub parent: Option<String>,
    /// The program's own JSON (an entry's limits).
    pub data: Option<Value>,
    /// When its name or data last changed (Unix ms; 0 not known: the set's `layout_at`).
    pub changed: u64,
}

/// Who may see and change a top-level set: roles (`admin`, `operator`, `viewer`) and user
/// names.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rights {
    pub see: Vec<String>,
    pub edit: Vec<String>,
}

/// A folder indexed in place (a NAS share) and its switches.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Root {
    /// Its full path.
    pub path: PathBuf,
    /// The library may write there (moves, deletes, merges, uploads into it). Off: read-only
    /// to the library.
    pub write: bool,
    /// Every file taken in, not only media.
    pub all_files: bool,
    /// Its items, sets and aliases kept in the share's own `.library/`, so every server
    /// indexing it sees the same ids.
    pub shared_index: bool,
}

/// At most this many bytes of a holder's data on an item…
pub const MAX_DATA: usize = 8 * 1024;
/// …nested at most this deep (lists and maps)…
pub const MAX_DATA_DEPTH: usize = 16;
/// …and at most this many holders' data on one item.
pub const MAX_DATA_HOLDERS: usize = 32;
/// At most this many sets.
pub const MAX_SETS: usize = 10_000;
/// Sets at most this many levels deep.
pub const MAX_SET_DEPTH: usize = 16;
/// At most this many items in one set (its media items and its entries together).
pub const MAX_SET_ITEMS: usize = 50_000;
/// At most this many folders in one set…
pub const MAX_SET_FOLDERS: usize = 2_000;
/// …nested at most this deep (a folder at the set's top: 1).
pub const MAX_SET_FOLDER_DEPTH: usize = 8;
/// An entry's or a set folder's name: at most this many characters.
pub const MAX_SET_ENTRY_NAME: usize = 200;
/// An entry's kind: at most this many characters.
pub const MAX_SET_ENTRY_KIND: usize = 32;
/// A file's bytes sent inline, as base64 in the request (`replace {"content"}`, an entry's
/// `content` `{"base64"}`): at most this many (larger files are pushed as an upload is).
pub const MAX_INLINE_BYTES: usize = 4 * 1024 * 1024;
/// At most this many entries asked for by id in one request (`set_entries {"ids"}`).
pub const MAX_SET_ENTRIES_ASKED: usize = 1000;
/// One `set_changed` event names at most this many ids; a bigger change is told as
/// several (all but the last with `"more": true`).
pub const MAX_SET_EVENT_IDS: usize = 1000;
/// The sets' events kept for catching up (`set_changes`; not kept in the file).
pub const SET_EVENTS_KEPT: usize = 20_000;

/// The start of a refusal for a change sent against an older revision: then a space and
/// the thing as it is now, as JSON ([`changed_elsewhere`]).
pub const CHANGED_ELSEWHERE: &str = "changed_elsewhere";

/// The refusal for a change sent with revision `sent` of a thing now at `now` (an item's
/// or a set's JSON, with its `rev`): [`CHANGED_ELSEWHERE`], a space and `now`. The person
/// chooses: load that copy, or send again with `"overwrite": true`.
pub fn changed_elsewhere(now: &Value) -> String {
    format!("{CHANGED_ELSEWHERE} {now}")
}

/// Whether a change carrying request `v`'s `rev` may go ahead on a thing at revision
/// `now`: no `rev` given (latest wins), the same one, or `"overwrite": true`.
pub fn rev_ok(v: &Value, now: u64) -> bool {
    v["overwrite"] == true || v["rev"].as_u64().is_none_or(|r| r == now)
}

/// A deleted item waiting in the trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trashed {
    /// The item as it was.
    pub entry: Entry,
    /// When it was deleted (Unix seconds).
    pub at: u64,
    /// By whom (a machine's name).
    pub by: String,
    /// Merged into another item, not deleted: `{"into", …}` as the merge kept it (what an
    /// unmerge puts back).
    pub merged: Option<Value>,
}

/// A version an overwrite replaced (a change sent with `overwrite` over one made
/// elsewhere): kept for the trash's days, so a wrong choice can be undone.
#[derive(Debug, Clone, PartialEq)]
pub struct Replaced {
    /// Its own id (16 hex digits).
    pub id: String,
    /// What it was a version of: `item` or `set`.
    pub what: String,
    /// That item's or set's id.
    pub of: String,
    /// The item or set as it was ([`Entry`]'s or [`Set`]'s JSON as kept).
    pub was: Value,
    /// When it was replaced (Unix seconds), and by whom.
    pub at: u64,
    pub by: String,
}

impl Replaced {
    pub(crate) fn to_json(&self) -> Value {
        let mut v = json!({"id": self.id, "what": self.what, "of": self.of, "was": self.was,
            "at": self.at, "by": self.by});
        if self.file() {
            v["file"] = json!(true);
            v["size"] = self.was["size"].clone();
        }
        v
    }

    /// Whether it is an item's bytes as they were before new ones came
    /// ([`crate::replace`]): its file is kept in the trash under the version's id.
    pub fn file(&self) -> bool {
        self.what == "item" && self.was["file"] == true
    }

    pub(crate) fn from_json(v: &Value) -> Option<Replaced> {
        Some(Replaced {
            id: v["id"].as_str().filter(|i| is_id(i))?.to_owned(),
            what: v["what"].as_str()?.to_owned(),
            of: v["of"].as_str()?.to_owned(),
            was: v["was"].clone(),
            at: v["at"].as_u64().unwrap_or(0),
            by: v["by"].as_str().unwrap_or("").to_owned(),
        })
    }
}

/// What happened to an item or a set ([`Index::changes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Its place (ask from here next).
    pub seq: u64,
    /// `added`, `removed`, `changed` (renamed, moved, rewritten, hashed), or
    /// `removed_in_use`: deleted although held in use, its holders overridden on purpose
    /// ([`Index::delete_in_use`]); `set_changed`, `merged`, `unmerged`, `data_changed`.
    pub kind: &'static str,
    /// The item's id (a set's for `set_changed`).
    pub id: String,
    /// More about it, as fields beside `seq`, `kind` and `id` on the feed (`merged`:
    /// `{"into"}`; `set_changed`: `{"what", "rev", …}`).
    pub detail: Option<Value>,
}

/// A title's most characters ([`Index::set_info`]).
pub const MAX_TITLE: usize = 200;
/// An item's most tags.
pub const MAX_TAGS: usize = 20;
/// A tag's most characters.
pub const MAX_TAG: usize = 40;
/// At most this many items marked in use by one holder.
pub const MAX_MARKS: usize = 10_000;
/// At most this many holders of marks.
pub const MAX_HOLDERS: usize = 256;
/// A holder's name: at most this many bytes (as `LibraryServer::marks` has taken since
/// library v2).
pub const MAX_HOLDER_NAME: usize = 64;

/// The index.
#[derive(Debug, Default)]
pub struct Index {
    pub(crate) items: BTreeMap<String, Entry>,
    pub(crate) trash: BTreeMap<String, Trashed>,
    /// Versions overwrites replaced, by their own id ([`Replaced`]).
    pub(crate) replaced: BTreeMap<String, Replaced>,
    /// Holder → the ids it holds in use.
    pub(crate) marks: BTreeMap<String, BTreeSet<String>>,
    pub(crate) changes: VecDeque<Change>,
    pub(crate) seq: u64,
    pub(crate) dir: PathBuf,
    /// Days a deleted item stays in the trash (0 in a fresh index: [`TRASH_DAYS`]).
    pub(crate) trash_days: u64,
    /// The preview copies' settings (kept in the file only when not the defaults).
    pub(crate) previews: crate::proxy::Previews,
    /// The sync's size limit in MB (`None`: [`SYNC_MAX_MB`]; 0: none).
    pub(crate) sync_max_mb: Option<u64>,
    /// Items whose files a look found gone, with when (Unix seconds), oldest first: one
    /// whose file comes back is that item again ([`GONE_KEPT_S`]).
    pub(crate) gone: VecDeque<(Entry, u64)>,
    /// How long those are kept (0: [`GONE_KEPT_S`]).
    pub(crate) gone_kept_s: u64,
    /// Items a look found new, until their SHA-256 is worked out (not kept in the file):
    /// only such a one can be an item kept aside again by its SHA-256.
    pub(crate) fresh: BTreeSet<String>,
    /// Folders indexed in place (a NAS share), by name, with their switches: their
    /// items' paths `@NAME/…`.
    pub(crate) roots: BTreeMap<String, Root>,
    /// The library's folders as last looked at (not kept in the file).
    pub(crate) folders: Vec<String>,
    /// Path → ids and SHA-256 → ids, kept with `items` (through [`Index::put`] and
    /// [`Index::take`]) so a lookup doesn't scan every item (not kept in
    /// the file).
    pub(crate) paths: HashMap<String, BTreeSet<String>>,
    pub(crate) shas: HashMap<String, BTreeSet<String>>,
    /// An item's id → the ids attached to it (kept with `items`; not kept in the file).
    pub(crate) attached: HashMap<String, BTreeSet<String>>,
    /// Aliases: an id merged into another → the id it answers as now (kept for ever).
    pub(crate) aliases: BTreeMap<String, String>,
    /// The other way: an item's id → its aliases (kept with `aliases`; not in the file).
    pub(crate) alias_of: HashMap<String, BTreeSet<String>>,
    /// The sets, by id (with what changed in them since the last write: [`Sets`]), and the
    /// top-level ones in order.
    pub(crate) sets: Sets,
    pub(crate) top_sets: Vec<String>,
    /// What the files on disk hold now ([`journal`]).
    pub(crate) written: std::cell::RefCell<journal::Written>,
    /// What this server knows of the shares whose index is kept on them ([`shared`]).
    pub(crate) shares: std::cell::RefCell<BTreeMap<String, shared::ShareState>>,
    /// Holders' marks at other campuses on synced items, as `HOLDER@CAMPUS` → ids
    /// ([`crate::sync`]; not kept in the file).
    pub(crate) far_marks: BTreeMap<String, BTreeSet<String>>,
    /// Per item, set or entry, the campuses that no longer have it while it stays here
    /// (`[{"campus", "name", "at"}]`; the sync's, not kept in the index).
    pub(crate) far_gone: BTreeMap<String, Value>,
    /// The sync's campuses (this one too), by id, with their names (`null` until said;
    /// the sync's, not kept in the index).
    pub(crate) campus_names: BTreeMap<String, Value>,
    /// The sets' events (`set_changed`), the last [`SET_EVENTS_KEPT`], for catching up
    /// ([`Index::set_changes`]; not kept in the file).
    pub(crate) set_events: VecDeque<Change>,
    /// Every set event after this place is in `set_events` (the place at the open, or of
    /// the last one let go of).
    pub(crate) set_events_from: u64,
}

/// An indexed folder's name ([`Index::add_root`]): 1–32 letters, digits, `-`, `_`.
fn root_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Takes `id` from `key`'s ids in a lookup (the key dropped once it has none).
fn unlink(map: &mut HashMap<String, BTreeSet<String>>, key: &str, id: &str) {
    if let Some(ids) = map.get_mut(key) {
        ids.remove(id);
        if ids.is_empty() {
            map.remove(key);
        }
    }
}

pub(crate) fn new_id() -> String {
    idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
}

/// Whether `id` is one of the library's ids (16 hex digits, [`new_id`]). Every id read from
/// a file, a share or another campus is held to it: ids name files in the trash.
pub(crate) fn is_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `sha` is a SHA-256 in hex (64 digits): it names files on their way in.
pub(crate) fn is_sha(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `path` is a library path that stays inside its folder (`a/b.mp4`, or
/// `@NAME/a/b.mp4` in an indexed folder): no empty, `.` or `..` part, no backslash, no NUL,
/// not absolute, and on Windows no drive (`C:`; elsewhere a plain name). Every path read
/// from a file, a share or another campus is held to it.
pub(crate) fn is_safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', '\0'])
        && path.split('/').enumerate().all(|(i, p)| {
            let b = p.as_bytes();
            let drive = cfg!(windows) && b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic();
            !p.is_empty() && p != "." && p != ".." && !(i == 0 && drive)
        })
}

/// The strings of JSON array `v` (others left out).
fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(str::to_owned))
        .collect()
}

/// What a file is by its name's ending, for an item ([`Entry::kind`]):
/// [`crate::filekinds::kind_by_name`].
pub fn kind_for(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    crate::filekinds::kind_by_name(name).to_owned()
}

/// The library's top-level folder of exports (a desk's mixes, stems and tracks written as
/// files): what is in it stays on this campus, as a recording does ([`Entry::local_only`]).
pub const EXPORTS: &str = "Exports";

/// Whether library path `path` is inside the library's [`EXPORTS`] folder (its name in
/// any case: the same folder on a system that ignores case).
pub fn in_exports(path: &str) -> bool {
    path.split_once('/')
        .is_some_and(|(top, rest)| top.eq_ignore_ascii_case(EXPORTS) && !rest.is_empty())
}

impl Entry {
    /// Whether it stays on this campus: a recording, or a file in the library's exports
    /// ([`in_exports`]). Never synced, whatever set it is in. Known from its place and
    /// kind alone, so a look at the folder and a reopen keep it.
    pub fn local_only(&self) -> bool {
        self.kind == crate::recording::KIND || in_exports(&self.path)
    }

    /// A new item with id `id` for the file at `path` with `size` and `mtime`, come in now.
    pub fn new(id: String, path: String, size: u64, mtime: u64) -> Entry {
        Entry {
            kind: kind_for(&path),
            id,
            path,
            size,
            mtime,
            added: idn_common::epoch::secs(),
            ..Default::default()
        }
    }

    /// Its data of `holder`, as JSON.
    pub fn data_of(&self, holder: &str) -> Option<Value> {
        self.data
            .get(holder)
            .and_then(|t| serde_json::from_str(t).ok())
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut v = json!({"id": self.id, "path": self.path, "size": self.size, "mtime": self.mtime,
            "sha256": self.sha256, "added": self.added, "title": self.title, "tags": self.tags,
            "kind": self.kind, "rev": self.rev});
        if let Some(a) = &self.attached_to {
            v["attached_to"] = json!(a);
            v["role"] = json!(self.role);
        }
        if !self.data.is_empty() {
            v["data"] = Value::Object(
                self.data
                    .keys()
                    .filter_map(|h| Some((h.clone(), self.data_of(h)?)))
                    .collect(),
            );
        }
        if let Some(f) = &self.font {
            v["font"] = json!({"family": f.family, "style": f.style, "weight": f.weight});
        }
        if self.used > 0 {
            v["used"] = json!(self.used);
        }
        if self.away {
            v["away"] = json!(true);
        }
        v
    }

    /// As kept (`None`: not one: an id, path, SHA-256 or attachment that isn't one, read
    /// from a file anyone with the share may have written).
    pub(crate) fn from_json(v: &Value) -> Option<Entry> {
        let path = v["path"].as_str().filter(|p| is_safe_path(p))?.to_owned();
        let sha256 = match &v["sha256"] {
            Value::Null => None,
            x => Some(x.as_str().filter(|s| is_sha(s))?.to_owned()),
        };
        let attached_to = match &v["attached_to"] {
            Value::Null => None,
            x => Some(x.as_str().filter(|s| is_id(s))?.to_owned()),
        };
        Some(Entry {
            id: v["id"].as_str().filter(|i| is_id(i))?.to_owned(),
            size: v["size"].as_u64().unwrap_or(0),
            mtime: v["mtime"].as_u64().unwrap_or(0),
            sha256,
            added: v["added"].as_u64().unwrap_or(0),
            title: v["title"].as_str().unwrap_or("").to_owned(),
            tags: strings(&v["tags"]),
            kind: v["kind"]
                .as_str()
                .map_or_else(|| kind_for(&path), str::to_owned),
            attached_to,
            role: v["role"].as_str().unwrap_or("").to_owned(),
            data: v["data"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(h, d)| (h.clone(), d.to_string()))
                .collect(),
            rev: v["rev"].as_u64().unwrap_or(0),
            font: v["font"].as_object().map(|f| FontNames {
                family: f["family"].as_str().unwrap_or("").to_owned(),
                style: f["style"].as_str().unwrap_or("").to_owned(),
                weight: f["weight"].as_u64().unwrap_or(400).min(1000) as u16,
            }),
            used: v["used"].as_u64().unwrap_or(0),
            away: v["away"] == true,
            path,
        })
    }
}

impl Trashed {
    pub(crate) fn to_json(&self) -> Value {
        let mut v = json!({"entry": self.entry.to_json(), "at": self.at, "by": self.by});
        if let Some(m) = &self.merged {
            v["merged"] = m.clone();
        }
        v
    }

    pub(crate) fn from_json(v: &Value) -> Option<Trashed> {
        Some(Trashed {
            entry: Entry::from_json(&v["entry"])?,
            at: v["at"].as_u64().unwrap_or(0),
            by: v["by"].as_str().unwrap_or("").to_owned(),
            merged: (!v["merged"].is_null()).then(|| v["merged"].clone()),
        })
    }
}

impl Rights {
    pub(crate) fn to_json(&self) -> Value {
        json!({"see": self.see, "edit": self.edit})
    }

    pub(crate) fn from_json(v: &Value) -> Option<Rights> {
        v.is_object().then(|| Rights {
            see: strings(&v["see"]),
            edit: strings(&v["edit"]),
        })
    }
}

/// The ids of JSON array `v` (others left out).
fn ids_of(v: &Value) -> Vec<String> {
    strings(v).into_iter().filter(|i| is_id(i)).collect()
}

/// Field `k` of `v` as an id (`None` when it is missing or not one).
fn id_field(v: &Value, k: &str) -> Option<String> {
    v[k].as_str().filter(|i| is_id(i)).map(str::to_owned)
}

impl SetEntry {
    /// As the library keeps it: `{"id", "kind", "name", "item"?, "data"?, "rev",
    /// "conflict_of"?, "conflict_by"? (the campus's id), "chosen_at"?, "changed"?}`.
    pub fn to_json(&self) -> Value {
        let mut v = json!({"id": self.id, "kind": self.kind, "name": self.name, "rev": self.rev});
        if let Some(i) = &self.item {
            v["item"] = json!(i);
        }
        if let Some(d) = &self.data {
            v["data"] = d.clone();
        }
        if let Some(c) = &self.conflict_of {
            v["conflict_of"] = json!(c);
        }
        if let Some(c) = &self.conflict_by {
            v["conflict_by"] = json!(c);
        }
        if self.chosen_at != 0 {
            v["chosen_at"] = json!(self.chosen_at);
        }
        if self.changed != 0 {
            v["changed"] = json!(self.changed);
        }
        v
    }

    /// As kept or answered (`None`: no id). An `item` or `conflict_of` that isn't an id
    /// is left out; `conflict_by` is the campus's id, or `{"campus"}` as answered.
    pub fn from_json(v: &Value) -> Option<SetEntry> {
        Some(SetEntry {
            id: id_field(v, "id")?,
            kind: v["kind"].as_str().unwrap_or("").to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            item: id_field(v, "item"),
            data: v.get("data").filter(|d| !d.is_null()).cloned(),
            rev: v["rev"].as_u64().unwrap_or(0),
            conflict_of: id_field(v, "conflict_of"),
            conflict_by: id_field(v, "conflict_by")
                .or_else(|| id_field(&v["conflict_by"], "campus")),
            chosen_at: v["chosen_at"].as_u64().unwrap_or(0),
            changed: v["changed"].as_u64().unwrap_or(0),
        })
    }
}

impl SetFolder {
    /// As the library answers and keeps it: `{"id", "name", "parent"?, "data"?,
    /// "changed"?}`.
    pub fn to_json(&self) -> Value {
        let mut v = json!({"id": self.id, "name": self.name});
        if let Some(p) = &self.parent {
            v["parent"] = json!(p);
        }
        if let Some(d) = &self.data {
            v["data"] = d.clone();
        }
        if self.changed != 0 {
            v["changed"] = json!(self.changed);
        }
        v
    }

    /// As kept (`None`: no id).
    pub fn from_json(v: &Value) -> Option<SetFolder> {
        Some(SetFolder {
            id: id_field(v, "id")?,
            name: v["name"].as_str().unwrap_or("").to_owned(),
            parent: id_field(v, "parent"),
            data: v.get("data").filter(|d| !d.is_null()).cloned(),
            changed: v["changed"].as_u64().unwrap_or(0),
        })
    }
}

/// The times of JSON object `v` by key (`""` or an id), others left out.
fn times_of(v: &Value) -> BTreeMap<String, u64> {
    v.as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.is_empty() || is_id(k))
        .filter_map(|(k, t)| Some((k.clone(), t.as_u64()?)))
        .collect()
}

/// What [`Set::stamp_since`] found and stamped: things put in another list than they
/// were in, and lists whose order changed (both of those that were there before), and
/// whether anything was stamped at all (new ones and new lists too).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stamped {
    pub moved: Vec<String>,
    pub ordered: Vec<String>,
    pub any: bool,
}

/// The ids `media` says are media items in `layout`, from list `key` on, each folder's
/// list walked where the folder stands (each folder once).
fn walk_layout(
    layout: &BTreeMap<String, Vec<String>>,
    key: &str,
    media: &dyn Fn(&str) -> bool,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<String>,
) {
    for id in layout.get(key).into_iter().flatten() {
        if media(id) {
            out.push(id.clone());
        } else if layout.contains_key(id) && seen.insert(id.clone()) {
            walk_layout(layout, id, media, seen, out);
        }
    }
}

impl Set {
    /// As the library answers and keeps it (the items as kept: the answers list them as
    /// they are now).
    pub fn to_json(&self) -> Value {
        let mut v = json!({"id": self.id, "name": self.name, "parent": self.parent,
            "holder": self.holder, "items": self.items, "children": self.children,
            "rights": self.rights.as_ref().map(Rights::to_json), "rev": self.rev,
            "entries": self.entries.values().map(SetEntry::to_json).collect::<Vec<_>>(),
            "folders": self.folders.values().map(SetFolder::to_json).collect::<Vec<_>>(),
            "layout": self.layout, "layout_at": self.layout_at,
            "placed": self.placed, "ordered": self.ordered});
        if let Some(b) = &self.layout_by {
            v["layout_by"] = b.clone();
        }
        v
    }

    /// As kept or answered (one kept before entries and folders: its items its whole
    /// layout).
    pub fn from_json(v: &Value) -> Option<Set> {
        let mut s = Set {
            id: v["id"].as_str().filter(|i| is_id(i))?.to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            parent: v["parent"].as_str().filter(|i| is_id(i)).map(str::to_owned),
            holder: v["holder"].as_str().map(str::to_owned),
            items: ids_of(&v["items"]),
            children: ids_of(&v["children"]),
            rights: Rights::from_json(&v["rights"]),
            rev: v["rev"].as_u64().unwrap_or(0),
            entries: v["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(SetEntry::from_json)
                .map(|e| (e.id.clone(), e))
                .collect(),
            folders: v["folders"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(SetFolder::from_json)
                .map(|f| (f.id.clone(), f))
                .collect(),
            layout: v["layout"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| k.is_empty() || is_id(k))
                .map(|(k, l)| (k.clone(), ids_of(l)))
                .collect(),
            layout_at: v["layout_at"].as_u64().unwrap_or(0),
            layout_by: v.get("layout_by").filter(|b| b.is_object()).cloned(),
            placed: times_of(&v["placed"]),
            ordered: times_of(&v["ordered"]),
        };
        s.settle();
        Some(s)
    }

    /// Puts right what always holds, after any change to the set (made here, read from a
    /// file, or brought by the sync):
    /// - every entry, folder and media item of the set is in exactly one layout list (the
    ///   first place it is met, walking from the top); ids the set doesn't have are
    ///   dropped; the list of a folder no longer there is added to the end of the top;
    ///   a folder in no list (or only in a loop of folders) goes to the end of the top
    ///   with its own list; an entry or media item in no list too;
    /// - a folder's `parent` is the folder whose list holds it (the layout is the truth);
    /// - the media items inside each list are in the order `items` has them (a change to
    ///   `items` reorders them in place; a change to the layout calls
    ///   [`items_follow_layout`](Self::items_follow_layout) first, so its order holds);
    /// - `items` is the media items in layout order, each folder walked where it stands;
    /// - every thing in the layout has a time in `placed`, every list one in `ordered` and
    ///   every folder its `changed` (one not known, as in a set kept before these were:
    ///   `layout_at`); `layout_at` is the newest of them.
    ///
    /// A set with no entries and no folders: its layout is `{"": items}`.
    pub(crate) fn settle(&mut self) {
        let mut once = BTreeSet::new();
        self.items.retain(|i| once.insert(i.clone()));
        let place: HashMap<String, usize> = self
            .items
            .iter()
            .enumerate()
            .map(|(n, i)| (i.clone(), n))
            .collect();
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        {
            let (entries, folders) = (&self.entries, &self.folders);
            let known = |id: &str| {
                entries.contains_key(id) || folders.contains_key(id) || place.contains_key(id)
            };
            let mut lists = std::mem::take(&mut self.layout);
            let mut placed: BTreeSet<String> = BTreeSet::new();
            let mut todo = vec![String::new()];
            loop {
                // (Depth-first from what is placed: each folder's list walked once, after
                // the folder found its place, so the folders form a tree.)
                while let Some(key) = todo.pop() {
                    let kept: Vec<String> = lists
                        .remove(&key)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|id| known(id) && placed.insert(id.clone()))
                        .collect();
                    todo.extend(kept.iter().filter(|i| folders.contains_key(*i)).cloned());
                    out.entry(key).or_default().extend(kept);
                }
                // What the lists of folders no longer there hold: to the top.
                let mut more = Vec::new();
                let orphans: Vec<String> = lists
                    .keys()
                    .filter(|k| !folders.contains_key(*k))
                    .cloned()
                    .collect();
                for k in orphans {
                    for id in lists.remove(&k).unwrap_or_default() {
                        if known(&id) && placed.insert(id.clone()) {
                            more.push(id);
                        }
                    }
                }
                // A folder in no list walked: one at a time, one no other such folder
                // holds first, so what it holds stays in it.
                if more.is_empty() {
                    let held: BTreeSet<&String> = lists.values().flatten().collect();
                    let loose: Vec<String> = folders
                        .keys()
                        .filter(|f| !placed.contains(*f))
                        .cloned()
                        .collect();
                    let pick = loose
                        .iter()
                        .find(|f| !held.contains(f))
                        .or(loose.first())
                        .cloned();
                    if let Some(f) = pick {
                        placed.insert(f.clone());
                        more.push(f);
                    }
                }
                if more.is_empty() {
                    break;
                }
                todo.extend(more.iter().filter(|i| folders.contains_key(*i)).cloned());
                out.entry(String::new()).or_default().extend(more);
            }
            // Entries and media items in no list: at the end of the top.
            let mut tail: Vec<String> = Vec::new();
            for id in entries.keys().chain(self.items.iter()) {
                if placed.insert(id.clone()) {
                    tail.push(id.clone());
                }
            }
            out.entry(String::new()).or_default().extend(tail);
        }
        for (k, list) in &out {
            for id in list {
                if let Some(f) = self.folders.get_mut(id) {
                    f.parent = (!k.is_empty()).then(|| k.clone());
                }
            }
        }
        // The media items in each list in the order `items` has them, in their places.
        for list in out.values_mut() {
            let slots: Vec<usize> = (0..list.len())
                .filter(|n| place.contains_key(&list[*n]))
                .collect();
            let mut media: Vec<String> = slots.iter().map(|n| list[*n].clone()).collect();
            media.sort_by_key(|i| place[i]);
            for (n, m) in slots.into_iter().zip(media) {
                list[n] = m;
            }
        }
        let mut items = Vec::with_capacity(self.items.len());
        walk_layout(
            &out,
            "",
            &|i| place.contains_key(i),
            &mut BTreeSet::new(),
            &mut items,
        );
        // A time for each thing, each list and each folder (one not known: the layout's),
        // none for what is gone; the layout's the newest of them.
        let at = self.layout_at;
        let mut was = std::mem::take(&mut self.placed);
        self.placed = out
            .values()
            .flatten()
            .map(|id| (id.clone(), was.remove(id).unwrap_or(at)))
            .collect();
        let mut was = std::mem::take(&mut self.ordered);
        self.ordered = out
            .keys()
            .map(|k| (k.clone(), was.remove(k).unwrap_or(at)))
            .collect();
        for f in self.folders.values_mut().filter(|f| f.changed == 0) {
            f.changed = at;
        }
        self.layout_at = self
            .placed
            .values()
            .chain(self.ordered.values())
            .chain(self.folders.values().map(|f| &f.changed))
            .fold(at, |a, t| a.max(*t));
        self.layout = out;
        self.items = items;
    }

    /// `items` put in the layout's order (each folder walked where it stands), any in no
    /// list kept after them: what a change to the layout calls before
    /// [`settle`](Self::settle), so that its order holds over the items' old one.
    pub(crate) fn items_follow_layout(&mut self) {
        let mine: BTreeSet<&str> = self.items.iter().map(String::as_str).collect();
        let mut now = Vec::with_capacity(self.items.len());
        walk_layout(
            &self.layout,
            "",
            &|i| mine.contains(i),
            &mut BTreeSet::new(),
            &mut now,
        );
        let walked: BTreeSet<&str> = now.iter().map(String::as_str).collect();
        let rest: Vec<String> = self
            .items
            .iter()
            .filter(|i| !walked.contains(i.as_str()))
            .cloned()
            .collect();
        now.extend(rest);
        self.items = now;
    }

    /// The list (folder id, "" the top) that holds `id`.
    pub(crate) fn list_of(&self, id: &str) -> Option<&str> {
        self.layout
            .iter()
            .find(|(_, l)| l.iter().any(|x| x == id))
            .map(|(k, _)| k.as_str())
    }

    /// When entry, folder or media item `id` was last put in the list it is in (Unix ms;
    /// one not known: `layout_at`).
    pub fn placed_at(&self, id: &str) -> u64 {
        self.placed.get(id).copied().unwrap_or(self.layout_at)
    }

    /// When list `list`'s order was last given (a folder's id, "" the top; Unix ms; one
    /// not known: `layout_at`).
    pub fn ordered_at(&self, list: &str) -> u64 {
        self.ordered.get(list).copied().unwrap_or(self.layout_at)
    }

    /// When folder `id`'s name or data last changed (Unix ms; one not known:
    /// `layout_at`).
    pub fn folder_changed_at(&self, id: &str) -> u64 {
        self.folders
            .get(id)
            .map(|f| f.changed)
            .filter(|t| *t != 0)
            .unwrap_or(self.layout_at)
    }

    /// `id` put where it is at `at` (`layout_at` raised to it when newer).
    pub fn set_placed(&mut self, id: &str, at: u64) {
        self.placed.insert(id.to_owned(), at);
        self.layout_at = self.layout_at.max(at);
    }

    /// List `list`'s order given at `at` (`layout_at` raised to it when newer).
    pub fn set_ordered(&mut self, list: &str, at: u64) {
        self.ordered.insert(list.to_owned(), at);
        self.layout_at = self.layout_at.max(at);
    }

    /// Folder `id`'s name or data changed at `at` (`layout_at` raised to it when newer).
    pub fn set_folder_changed(&mut self, id: &str, at: u64) {
        if let Some(f) = self.folders.get_mut(id) {
            f.changed = at;
            self.layout_at = self.layout_at.max(at);
        }
    }

    /// The time for a change made now: Unix ms, later than every time the set holds.
    pub fn time_now(&self) -> u64 {
        idn_common::epoch::millis().max(self.layout_at + 1)
    }

    /// Stamps with time `at` what changed since the layout was `was`: each thing in
    /// another list than it was (or new) as placed, each list whose order changed (or new)
    /// as ordered. What it found ([`Stamped`]).
    pub fn stamp_since(&mut self, was: &BTreeMap<String, Vec<String>>, at: u64) -> Stamped {
        let list_was: HashMap<&str, &str> = was
            .iter()
            .flat_map(|(k, l)| l.iter().map(move |i| (i.as_str(), k.as_str())))
            .collect();
        let (mut put, mut st) = (Vec::new(), Stamped::default());
        let mut lists = Vec::new();
        for (k, l) in &self.layout {
            for id in l {
                match list_was.get(id.as_str()) {
                    Some(w) if *w == k.as_str() => {}
                    Some(_) => {
                        st.moved.push(id.clone());
                        put.push(id.clone());
                    }
                    None => put.push(id.clone()),
                }
            }
            match was.get(k) {
                None => lists.push(k.clone()),
                Some(w) => {
                    // (The order of those in the list both before and now.)
                    let now: HashSet<&str> = l.iter().map(String::as_str).collect();
                    let before: HashSet<&str> = w.iter().map(String::as_str).collect();
                    let a = w.iter().filter(|i| now.contains(i.as_str()));
                    let b = l.iter().filter(|i| before.contains(i.as_str()));
                    if a.ne(b) {
                        st.ordered.push(k.clone());
                        lists.push(k.clone());
                    }
                }
            }
        }
        st.any = !put.is_empty() || !lists.is_empty();
        for id in &put {
            self.set_placed(id, at);
        }
        for k in &lists {
            self.set_ordered(k, at);
        }
        st
    }

    /// How deep folder `id` is (a folder at the top: 1; the top itself, "": 0).
    pub(crate) fn folder_depth(&self, id: &str) -> usize {
        let (mut n, mut at) = (0, Some(id));
        while let Some(f) = at
            .filter(|f| !f.is_empty())
            .and_then(|f| self.folders.get(f))
        {
            n += 1;
            if n > self.folders.len() {
                break;
            }
            at = f.parent.as_deref();
        }
        n
    }

    /// Folder `id` and every folder in it (at any depth), with each one's level (`id`: 1).
    pub(crate) fn folder_branch(&self, id: &str) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut todo = vec![(id.to_owned(), 1)];
        while let Some((f, level)) = todo.pop() {
            if !seen.insert(f.clone()) {
                continue;
            }
            for x in self.layout.get(&f).into_iter().flatten().rev() {
                if self.folders.contains_key(x) {
                    todo.push((x.clone(), level + 1));
                }
            }
            out.push((f, level));
        }
        out
    }
}

impl Root {
    pub(crate) fn to_json(&self) -> Value {
        json!({"path": self.path.to_string_lossy(), "write": self.write,
            "all_files": self.all_files, "shared_index": self.shared_index})
    }

    /// As kept: an object, or (before the switches) the path alone.
    pub(crate) fn from_json(v: &Value) -> Option<Root> {
        if let Some(p) = v.as_str() {
            return Some(Root {
                path: PathBuf::from(p),
                ..Default::default()
            });
        }
        Some(Root {
            path: PathBuf::from(v["path"].as_str()?),
            write: v["write"] == true,
            all_files: v["all_files"] == true,
            shared_index: v["shared_index"] == true,
        })
    }
}

impl Index {
    /// The index of the library at `dir` (empty when there is none yet). One that can't
    /// be read is set aside (said in the log) and the index starts empty: [`Index::load`]
    /// refuses instead.
    pub fn open(dir: &Path) -> Index {
        Index::load(dir).unwrap_or_else(|e| {
            let mut path = dir.join(META_DIR).join(INDEX_FILE);
            if !path.is_file() {
                path = dir.join(META_DIR).join(OLD_INDEX_FILE);
            }
            let why = idn_common::fsutil::load_saved(&path, |_| None::<()>)
                .err()
                .unwrap_or_else(|| e.to_string());
            idn_open_protocol::log::log(&format!("library: {why}"));
            Index {
                dir: dir.to_owned(),
                ..Default::default()
            }
        })
    }

    /// The index of the library at `dir` (empty when there is none yet); an error when
    /// its file is there but can't be read (read as empty, every item got a new
    /// id, and marks, the trash and the indexed folders were lost at the next save).
    pub fn load(dir: &Path) -> io::Result<Index> {
        let mut ix = Index {
            dir: dir.to_owned(),
            ..Default::default()
        };
        // (Its file, else one kept as JSON before: brought over at the next write.)
        let read = |path: &Path| match std::fs::read(path) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        };
        let unreadable = |path: &Path, why: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} can't be read ({why}): put it right, or move it away to start the \
                     index afresh",
                    path.display()
                ),
            )
        };
        let (v, old) = match read(&ix.file())? {
            Some(b) => {
                let v = journal::read_snapshot(&b)
                    .ok_or_else(|| unreadable(&ix.file(), "damaged or cut short".into()))?;
                (v, false)
            }
            None => match read(&ix.old_file())? {
                Some(b) => {
                    let v = serde_json::from_slice::<Value>(&b)
                        .map_err(|e| unreadable(&ix.old_file(), e.to_string()))?;
                    (v, true)
                }
                None => {
                    journal::replay(&mut ix, false)?;
                    ix.set_events_start();
                    ix.follow_all();
                    return Ok(ix);
                }
            },
        };
        ix.take_meta(&v);
        for e in v["items"].as_array().into_iter().flatten() {
            if let Some(e) = Entry::from_json(e) {
                ix.put(e);
            }
        }
        for t in v["trash"].as_array().into_iter().flatten() {
            if let Some(t) = Trashed::from_json(t) {
                ix.trash.insert(t.entry.id.clone(), t);
            }
        }
        ix.take_gone(&v["gone"]);
        if let Some(m) = v["marks"].as_object() {
            for (holder, ids) in m {
                ix.marks
                    .insert(holder.clone(), strings(ids).into_iter().collect());
            }
        }
        for s in v["sets"].as_array().into_iter().flatten() {
            if let Some(s) = Set::from_json(s) {
                ix.sets.insert(s.id.clone(), s);
            }
        }
        if let Some(a) = v["aliases"].as_object() {
            for (from, to) in a {
                if let Some(to) = to.as_str().filter(|t| is_id(t) && is_id(from)) {
                    ix.put_alias(from, to);
                }
            }
        }
        for r in v["replaced"].as_array().into_iter().flatten() {
            if let Some(r) = Replaced::from_json(r) {
                ix.replaced.insert(r.id.clone(), r);
            }
        }
        // The changes since the snapshot, from the journal.
        journal::replay(&mut ix, old)?;
        ix.set_events_start();
        ix.follow_all();
        Ok(ix)
    }

    /// The sets' events kept from the place now on (those before it are not known here).
    fn set_events_start(&mut self) {
        self.set_events.clear();
        self.set_events_from = self.seq;
    }

    /// The settings and counters kept beside the items ("meta" in the file and journal).
    fn meta_json(&self) -> Value {
        let mut v = json!({
            "seq": self.seq,
            "trash_days": self.trash_days,
            "roots": self.roots.iter().map(|(n, r)| (n.clone(), r.to_json())).collect::<serde_json::Map<_, _>>(),
            "top_sets": self.top_sets,
        });
        if self.previews != crate::proxy::Previews::default() {
            v["previews"] = self.previews.to_json();
        }
        if let Some(mb) = self.sync_max_mb {
            v["sync_max_mb"] = json!(mb);
        }
        v
    }

    fn take_meta(&mut self, v: &Value) {
        self.seq = v["seq"].as_u64().unwrap_or(0);
        self.trash_days = v["trash_days"].as_u64().unwrap_or(0);
        // (Ones out of bounds, written by hand: the defaults.)
        self.previews = crate::proxy::Previews::default()
            .with(&v["previews"])
            .unwrap_or_default();
        self.sync_max_mb = v["sync_max_mb"]
            .as_u64()
            .filter(|mb| *mb <= SYNC_MAX_MB_MOST);
        self.roots = v["roots"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(n, r)| Some((n.clone(), Root::from_json(r)?)))
            .collect();
        self.top_sets = strings(&v["top_sets"]);
    }

    fn gone_json(&self) -> Value {
        json!(
            self.gone
                .iter()
                .map(|(e, at)| json!({"entry": e.to_json(), "at": at}))
                .collect::<Vec<_>>()
        )
    }

    fn take_gone(&mut self, v: &Value) {
        self.gone = v
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| {
                Some((
                    Entry::from_json(&g["entry"])?,
                    g["at"].as_u64().unwrap_or(0),
                ))
            })
            .collect();
    }

    /// The whole index as its snapshot file holds it.
    fn snapshot(&self) -> Value {
        self.snapshot_with(&self.sets)
    }

    /// [`snapshot`](Self::snapshot), with `sets` as its sets (the library's own part of an
    /// index with shares: [`Index::part`]).
    fn snapshot_with(&self, sets: &Sets) -> Value {
        let mut v = self.meta_json();
        v["items"] = json!(self.items.values().map(Entry::to_json).collect::<Vec<_>>());
        v["trash"] = json!(
            self.trash
                .values()
                .map(Trashed::to_json)
                .collect::<Vec<_>>()
        );
        v["marks"] = json!(self.marks);
        v["gone"] = self.gone_json();
        v["sets"] = json!(sets.values().map(Set::to_json).collect::<Vec<_>>());
        v["aliases"] = json!(self.aliases);
        v["replaced"] = json!(
            self.replaced
                .values()
                .map(Replaced::to_json)
                .collect::<Vec<_>>()
        );
        v
    }

    fn file(&self) -> PathBuf {
        self.dir.join(META_DIR).join(INDEX_FILE)
    }

    fn old_file(&self) -> PathBuf {
        self.dir.join(META_DIR).join(OLD_INDEX_FILE)
    }

    /// Writes what changed since the last write: a line in the journal for each item, set,
    /// alias or setting changed; the whole index once the journal is long (or at the
    /// first write), the journal then emptied.
    /// A share whose index is on it gets its part (when no other server wrote there since
    /// this one read it; else after [`Index::follow_shares`]).
    pub fn save(&self) -> io::Result<()> {
        self.save_parts(false)
    }

    /// Writes the whole index, the journal folded into it.
    pub fn save_whole(&self) -> io::Result<()> {
        self.save_parts(true)
    }

    /// [`save`](Self::save), what changed written as one journal record where each part of
    /// it is a different kind of thing (an item, a version, a set): a stop mid-write leaves
    /// all of it or none. (Write what was there before first, so only the change is in it.)
    pub fn save_as_one(&self) -> io::Result<()> {
        self.written.borrow_mut().together = true;
        let r = self.save_parts(false);
        self.written.borrow_mut().together = false;
        r
    }

    fn save_parts(&self, whole: bool) -> io::Result<()> {
        let shares = self.shared_roots();
        if shares.is_empty() {
            return journal::save(self, &self.sets, whole);
        }
        // The library's own part (its sets this index's own, not copied), then each
        // share's (one out of reach or busy now: kept for the next write).
        let own = self.part(None);
        own.written.swap(&self.written);
        let wrote = journal::save(&own, &self.sets, whole);
        own.written.swap(&self.written);
        wrote?;
        for n in shares {
            if let Err(e) = self.write_share(&n, whole) {
                idn_open_protocol::log::log(&format!("library: share {n}: not written: {e}"));
            }
        }
        Ok(())
    }

    /// How many lines the journal holds (not yet folded into the snapshot).
    pub(crate) fn journal_lines(&self) -> usize {
        journal::lines(self)
    }

    /// What id `id` answers as: the item an alias was merged into, else itself.
    pub fn resolve<'a>(&'a self, id: &'a str) -> &'a str {
        self.aliases.get(id).map_or(id, String::as_str)
    }

    /// Makes `from` an alias of item `to` (kept for ever; aliases of `from` follow it to
    /// `to`).
    pub(crate) fn put_alias(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        self.remove_alias(from);
        let followers: Vec<String> = self
            .alias_of
            .remove(from)
            .map(|s| s.into_iter().collect())
            .unwrap_or_default();
        for f in followers {
            self.aliases.insert(f.clone(), to.to_owned());
            self.alias_of.entry(to.to_owned()).or_default().insert(f);
        }
        self.aliases.insert(from.to_owned(), to.to_owned());
        self.alias_of
            .entry(to.to_owned())
            .or_default()
            .insert(from.to_owned());
    }

    /// `from` no longer an alias.
    pub(crate) fn remove_alias(&mut self, from: &str) {
        if let Some(to) = self.aliases.remove(from) {
            unlink(&mut self.alias_of, &to, from);
        }
    }

    /// Item `id`'s aliases (ids merged into it).
    pub fn aliases_of(&self, id: &str) -> Vec<String> {
        self.alias_of
            .get(id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The items attached to item `id`, with their roles.
    pub fn attachments_of(&self, id: &str) -> Vec<(String, String)> {
        self.attached
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|a| Some((a.clone(), self.items.get(a)?.role.clone())))
            .collect()
    }

    /// The sets, by id.
    pub fn sets(&self) -> &BTreeMap<String, Set> {
        &self.sets
    }

    /// Puts `e` among the items (in place of one with its id) and in the lookups.
    pub(crate) fn put(&mut self, e: Entry) {
        self.take(&e.id);
        if let Some(to) = &e.attached_to {
            self.attached
                .entry(to.clone())
                .or_default()
                .insert(e.id.clone());
        }
        self.paths
            .entry(e.path.clone())
            .or_default()
            .insert(e.id.clone());
        if let Some(sha) = &e.sha256 {
            self.shas
                .entry(sha.clone())
                .or_default()
                .insert(e.id.clone());
        }
        self.items.insert(e.id.clone(), e);
    }

    /// Takes item `id` out of the items and the lookups.
    pub(crate) fn take(&mut self, id: &str) -> Option<Entry> {
        let e = self.items.remove(id)?;
        self.fresh.remove(id);
        if let Some(to) = &e.attached_to {
            unlink(&mut self.attached, to, id);
        }
        unlink(&mut self.paths, &e.path, id);
        if let Some(sha) = &e.sha256 {
            unlink(&mut self.shas, sha, id);
        }
        Some(e)
    }

    pub(crate) fn note(&mut self, kind: &'static str, id: &str) {
        self.note_with(kind, id, None);
    }

    /// A change told on the feed with more about it ([`Change::detail`]). An item's
    /// `added`, `changed` and `data_changed` raise its [`Entry::rev`].
    pub(crate) fn note_with(&mut self, kind: &'static str, id: &str, detail: Option<Value>) {
        if matches!(kind, "added" | "changed" | "data_changed")
            && let Some(e) = self.items.get_mut(id)
        {
            e.rev += 1;
        }
        self.tell(kind, id, detail);
    }

    /// A change told on the feed as it is (its revision as it came: another server's,
    /// [`shared`]).
    pub(crate) fn tell(&mut self, kind: &'static str, id: &str, detail: Option<Value>) {
        self.seq += 1;
        if kind == "set_changed" {
            // (Kept apart too, for catching up.)
            self.set_events.push_back(Change {
                seq: self.seq,
                kind,
                id: id.to_owned(),
                detail: detail.clone(),
            });
            while self.set_events.len() > SET_EVENTS_KEPT {
                if let Some(c) = self.set_events.pop_front() {
                    self.set_events_from = c.seq;
                }
            }
        }
        self.changes.push_back(Change {
            seq: self.seq,
            kind,
            id: id.to_owned(),
            detail,
        });
        while self.changes.len() > CHANGES_KEPT {
            self.changes.pop_front();
        }
    }

    /// The sets' events after place `since` (`set_changed`, oldest first), or `None` when
    /// some after it are no longer kept (or were before this start, or `since` is past the
    /// newest): read the sets again then.
    pub fn set_changes(&self, since: u64) -> Option<Vec<&Change>> {
        if since > self.seq || since < self.set_events_from {
            return None;
        }
        let from = self.set_events.partition_point(|c| c.seq <= since);
        Some(self.set_events.range(from..).collect())
    }

    /// Item `id` changed in a way the folder doesn't show (its facts read): told as a
    /// change.
    pub fn note_changed(&mut self, id: &str) {
        if self.items.contains_key(id) {
            self.note("changed", id);
        }
    }

    /// The place of the newest change.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// The changes after place `since`, the place now, and whether some after `since`
    /// are no longer kept (or were before this start: read the catalog again).
    pub fn changes(&self, since: u64) -> (Vec<Change>, u64, bool) {
        let oldest = self.changes.front().map_or(self.seq + 1, |c| c.seq);
        // (A place past the newest: another index, or this one started again: missed.)
        let missed = since > self.seq || (since < self.seq && since + 1 < oldest);
        (
            self.changes
                .iter()
                .filter(|c| c.seq > since)
                .cloned()
                .collect(),
            self.seq,
            missed,
        )
    }

    /// Every item.
    pub fn items(&self) -> impl Iterator<Item = &Entry> {
        self.items.values()
    }

    /// The item `id` (an alias: the item it answers as).
    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.items.get(self.resolve(id))
    }

    /// Whether `id` is an item here or in the trash, or an alias.
    pub(crate) fn known(&self, id: &str) -> bool {
        self.items.contains_key(id) || self.trash.contains_key(id) || self.aliases.contains_key(id)
    }

    /// The item at `path`.
    pub fn by_path(&self, path: &str) -> Option<&Entry> {
        let id = self.paths.get(path)?.first()?;
        self.items.get(id)
    }

    /// The item with this SHA-256, if any (of copies, the one with the lowest id).
    pub fn by_sha(&self, sha: &str) -> Option<&Entry> {
        let id = self.shas.get(sha)?.first()?;
        self.items.get(id)
    }

    /// Looks at the folder again: new files get ids (or the id of the item that went away
    /// with the same size and time: moved or renamed), files gone are removed, rewritten
    /// ones lose their SHA-256 (worked out again). Says whether anything changed.
    pub fn rescan(&mut self) -> bool {
        match look(&self.dir, &self.roots) {
            Some(l) => self.apply(l, false),
            None => false,
        }
    }

    /// What [`look`] found taken in (as [`Index::rescan`]). `recheck`: the look was taken
    /// without the index held, so the index may have changed meanwhile (an upload placed,
    /// an item deleted, a folder indexed or dropped): an item not found is removed only if
    /// its file is gone now, a file found is added only if it is still there.
    pub fn apply(&mut self, look: Look, recheck: bool) -> bool {
        let Look {
            mut found,
            folders,
            recordings,
            unreachable,
        } = look;
        self.folders = folders;
        // (A folder indexed in place no longer: its files not taken in.)
        found.retain(|p, _| {
            !p.starts_with('@')
                || p[1..]
                    .split_once('/')
                    .is_some_and(|(n, _)| self.roots.contains_key(n))
        });
        // An indexed folder (or any folder, or file) out of reach now: its items kept as
        // they were, not removed for a share that is down a moment.
        for e in self.items.values() {
            if unreachable.iter().any(|u| out_of_reach(&e.path, u)) {
                found.insert(e.path.clone(), (e.size, e.mtime));
            }
        }
        let here = |ix: &Index, path: &str| {
            ix.full(path).is_some_and(|f| {
                f.is_file()
                    || (crate::recording::item_path(path) && crate::recording::is_recording(&f))
            })
        };
        // An item's new kind, when the look found it another: a recording is one by its
        // place and its folder alone. (One out of reach: as it was.)
        let kind_now = |path: &str, kind: &str| -> Option<String> {
            let rec = recordings.contains(path);
            if rec == (kind == crate::recording::KIND)
                || unreachable.iter().any(|u| out_of_reach(path, u))
            {
                return None;
            }
            Some(if rec {
                crate::recording::KIND.to_owned()
            } else {
                kind_for(path)
            })
        };
        let mut changed = false;
        let now = idn_common::epoch::secs();
        self.let_go_of_gone(now);
        // Gone: their paths no longer there (kept aside to match a move, by size and time).
        let gone_ids: Vec<String> = self
            .items
            .values()
            .filter(|e| {
                !e.away && !found.contains_key(&e.path) && !(recheck && here(self, &e.path))
            })
            .map(|e| e.id.clone())
            .collect();
        let mut gone: HashMap<(u64, u64), Vec<Entry>> = HashMap::new();
        let mut gone_order = Vec::with_capacity(gone_ids.len());
        for id in gone_ids {
            if let Some(e) = self.take(&id) {
                gone_order.push(id);
                gone.entry((e.size, e.mtime)).or_default().push(e);
            }
        }
        for (path, (size, mtime)) in found {
            // (By the path lookup kept with the items: a map of every item was made here
            // at each rescan.)
            let id = self.paths.get(&path).and_then(|ids| ids.first()).cloned();
            // (A file where a recording was, or the other way: its kind as found now.)
            if let Some(id) = &id
                && let Some(k) = self.items.get(id).and_then(|e| kind_now(&path, &e.kind))
            {
                if let Some(e) = self.items.get_mut(id) {
                    e.kind = k;
                }
                self.note("changed", id);
                changed = true;
            }
            if let Some(e) = id.and_then(|id| self.items.get_mut(&id)) {
                // (Its file come: here now.)
                if e.away {
                    e.away = false;
                    let id = e.id.clone();
                    self.note("changed", &id);
                    changed = true;
                    let Some(e) = self.items.get_mut(&id) else {
                        continue;
                    };
                    if (e.size, e.mtime) != (size, mtime) {
                        (e.size, e.mtime) = (size, mtime);
                        if let Some(sha) = e.sha256.take() {
                            unlink(&mut self.shas, &sha, &id);
                        }
                    }
                    continue;
                }
                if (e.size, e.mtime) != (size, mtime) {
                    (e.size, e.mtime) = (size, mtime);
                    let id = e.id.clone();
                    if let Some(sha) = e.sha256.take() {
                        unlink(&mut self.shas, &sha, &id);
                    }
                    // (Rewritten in place: itself, never an item come back by its bytes.)
                    self.fresh.remove(&id);
                    self.note("changed", &id);
                    changed = true;
                }
                continue;
            }
            if recheck && !here(self, &path) {
                continue;
            }
            // A moved or renamed item: one gone with the same size and time.
            let moved = gone
                .get_mut(&(size, mtime))
                .filter(|v| !v.is_empty())
                .map(|v| v.remove(0));
            if let Some(mut e) = moved {
                if let Some(k) = kind_now(&path, &e.kind) {
                    e.kind = k;
                }
                e.path = path;
                let id = e.id.clone();
                self.put(e);
                self.note("changed", &id);
            } else if let Some(mut e) = self.back_from_gone(&path, size, mtime) {
                // An item a look found gone before: its file back (its old place first).
                if let Some(k) = kind_now(&path, &e.kind) {
                    e.kind = k;
                }
                e.path = path;
                let id = e.id.clone();
                self.put(e);
                self.note("added", &id);
            } else {
                let id = new_id();
                let mut e = Entry::new(id.clone(), path, size, mtime);
                if let Some(k) = kind_now(&e.path, &e.kind) {
                    e.kind = k;
                }
                self.put(e);
                if self.fresh.len() < GONE_KEPT_MAX {
                    self.fresh.insert(id.clone());
                }
                self.note("added", &id);
            }
            changed = true;
        }
        // The rest gone (told in the order they were found gone), kept aside a while: a
        // file that comes back is that item again.
        let mut left: HashMap<String, Entry> = gone
            .into_values()
            .flatten()
            .map(|e| (e.id.clone(), e))
            .collect();
        for id in gone_order {
            if let Some(e) = left.remove(&id) {
                self.note("removed", &id);
                self.gone.push_back((e, now));
                changed = true;
            }
        }
        while self.gone.len() > GONE_KEPT_MAX {
            self.gone.pop_front();
        }
        changed
    }

    /// How long an item whose file went away is kept aside ([`GONE_KEPT_S`]); 0: that.
    pub fn set_gone_kept_s(&mut self, s: u64) {
        self.gone_kept_s = s;
    }

    /// Items kept aside longer than [`Self::set_gone_kept_s`] let go of (at `now`).
    fn let_go_of_gone(&mut self, now: u64) {
        let keep = if self.gone_kept_s == 0 {
            GONE_KEPT_S
        } else {
            self.gone_kept_s
        };
        self.gone.retain(|(_, at)| now.saturating_sub(*at) < keep);
    }

    /// The item kept aside that a file at `path` with `size` and `mtime` is: the same
    /// size and time at that path first, else anywhere (the latest gone first); taken out
    /// of those kept aside. Never one whose id is an item now.
    fn back_from_gone(&mut self, path: &str, size: u64, mtime: u64) -> Option<Entry> {
        let fits = |e: &Entry| (e.size, e.mtime) == (size, mtime);
        let i = self
            .gone
            .iter()
            .rposition(|(e, _)| fits(e) && e.path == path && !self.items.contains_key(&e.id))
            .or_else(|| {
                self.gone
                    .iter()
                    .rposition(|(e, _)| fits(e) && !self.items.contains_key(&e.id))
            })?;
        self.gone.remove(i).map(|(e, _)| e)
    }

    /// The library's folders as last looked at ("Sunday", "Backgrounds/Easter"; not the
    /// indexed folders').
    pub fn folders(&self) -> &[String] {
        &self.folders
    }

    /// The library's folder and its indexed folders, for [`look`] taken without the index
    /// held.
    pub fn look_at(&self) -> (PathBuf, BTreeMap<String, Root>) {
        (self.dir.clone(), self.roots.clone())
    }

    /// Items still without a SHA-256: (id, path). Not recordings: a folder has none.
    pub fn unhashed(&self) -> Vec<(String, String)> {
        self.items
            .values()
            .filter(|e| e.sha256.is_none() && !e.away && e.kind != crate::recording::KIND)
            .map(|e| (e.id.clone(), e.path.clone()))
            .collect()
    }

    /// Item `id`'s SHA-256, worked out for the file at size and time `(size, mtime)` (not
    /// taken if the file changed since). Another item with it already: this one is the
    /// same file again (a copy), kept as its own item.
    ///
    /// A file that came in after an item went away (kept aside, [`GONE_KEPT_S`]) with
    /// that item's SHA-256 is that item again (copied back with another time): its new
    /// id is removed and the old one added at its place. Not one held in use.
    pub fn set_sha(&mut self, id: &str, at: (u64, u64), sha: String) {
        let Some(e) = self.items.get(id) else {
            return;
        };
        if (e.size, e.mtime) != at || e.sha256.is_some() {
            return;
        }
        let back = if self.fresh.remove(id) && self.holders(id).is_empty() {
            self.gone.iter().rposition(|(g, _)| {
                g.sha256.as_deref() == Some(sha.as_str()) && !self.items.contains_key(&g.id)
            })
        } else {
            None
        };
        if let Some(i) = back
            && let Some((mut old, _)) = self.gone.remove(i)
            && let Some(new) = self.take(id)
        {
            (old.path, old.size, old.mtime) = (new.path, new.size, new.mtime);
            old.sha256 = Some(sha);
            let old_id = old.id.clone();
            self.put(old);
            self.note("removed", id);
            self.note("added", &old_id);
            return;
        }
        if let Some(e) = self.items.get_mut(id) {
            self.shas
                .entry(sha.clone())
                .or_default()
                .insert(id.to_owned());
            e.sha256 = Some(sha);
            self.note("changed", id);
        }
    }

    /// A file just put in the library (an upload, an import): its item, given its
    /// SHA-256 at once, and a font's names `font` as read from its file: the background
    /// never hashes it, so never reads them as it does for a file found in the folder.
    pub fn add(&mut self, path: &str, sha: String, font: Option<FontNames>) -> io::Result<Entry> {
        let full = self
            .full(path)
            .ok_or_else(|| idn_common::err::invalid_input("no such folder"))?;
        let m = std::fs::metadata(full)?;
        let mut e = Entry {
            sha256: Some(sha),
            ..Entry::new(new_id(), path.to_owned(), m.len(), mtime_of(&m))
        };
        if e.kind == "font" {
            e.font = font;
        }
        self.put(e.clone());
        self.note("added", &e.id);
        Ok(e)
    }

    /// Gives item `id` a title (empty: its file's name) and tags (empty ones dropped; at
    /// most [`MAX_TAGS`] of [`MAX_TAG`] characters, a title [`MAX_TITLE`]). Its entry now.
    pub fn set_info(&mut self, id: &str, title: &str, tags: &[String]) -> Result<Entry, String> {
        let id = &self.resolve(id).to_owned();
        let e = self.items.get_mut(id).ok_or("no such item")?;
        e.title = title.trim().chars().take(MAX_TITLE).collect();
        e.tags = tags
            .iter()
            .map(|t| t.trim().chars().take(MAX_TAG).collect::<String>())
            .filter(|t| !t.is_empty())
            .take(MAX_TAGS)
            .collect();
        let e = e.clone();
        self.note("changed", id);
        Ok(e)
    }

    /// Moves item `id` into folder `folder` ("" the library's top, `@NAME/…` an indexed
    /// folder with its write switch on; made if missing), its id kept: "NAME (2)" beside
    /// one of the same name. Refused while anyone holds it in use (a link playing it reads
    /// its old place) unless `confirm` types back its file's name or id, and for an item of
    /// an indexed folder read-only to the library. A recording stays in `Recordings/`
    /// (elsewhere it would be a folder of files), and isn't moved while being made. Its
    /// entry now.
    pub fn move_to(
        &mut self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
    ) -> Result<Entry, String> {
        let (into, folder) = self.folder_place(folder)?;
        let id = &self.resolve(id).to_owned();
        let e = self.items.get(id).cloned().ok_or("no such item")?;
        if !self.may_write(&e.path) {
            return Err(READ_ONLY_SHARE.to_owned() + ": move it there");
        }
        if e.kind == crate::recording::KIND {
            self.not_growing(&e)?;
            if folder != crate::recording::FOLDER {
                return Err(format!(
                    "a recording stays in {}/ (elsewhere it would be a folder of files)",
                    crate::recording::FOLDER
                ));
            }
        }
        let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
        let holders = self.holders(id);
        let typed = confirm.unwrap_or("").trim();
        if !holders.is_empty() && (typed.is_empty() || (typed != name && typed != id)) {
            return Err(format!(
                "in use by {} (moving it anyway needs its name ({name}) or id typed back)",
                holders.join(", ")
            ));
        }
        if e.path.rsplit_once('/').map_or("", |(f, _)| f) == folder {
            return Ok(e);
        }
        std::fs::create_dir_all(&into).map_err(|x| x.to_string())?;
        let to = free_place(&into, &name);
        let from = self.full(&e.path).ok_or("no such folder")?;
        crate::merge::move_file(&from, &to).map_err(|x| x.to_string())?;
        let path = in_folder(&folder, &to);
        let Some(mut e) = self.take(id) else {
            return Err("no such item".into());
        };
        e.path = path;
        self.put(e.clone());
        self.note("changed", id);
        Ok(e)
    }

    /// Who holds item `id` in use.
    pub fn holders(&self, id: &str) -> Vec<String> {
        let id = self.resolve(id);
        self.marks
            .iter()
            .chain(&self.far_marks)
            .filter(|(_, s)| s.contains(id))
            .map(|(h, _)| h.clone())
            .collect()
    }

    /// `holder`'s marks: `set` replaces them all (re-synced after a restart), `add` and
    /// `remove` change some. The holder's marks now.
    ///
    /// Bounded (any machine could grow them without end): only ids of
    /// items here or in the trash are kept, at most [`MAX_MARKS`] a holder and
    /// [`MAX_HOLDERS`] holders.
    pub fn mark(&mut self, holder: &str, how: &str, ids: &[String]) -> Result<usize, String> {
        if holder.is_empty() || holder.len() > MAX_HOLDER_NAME {
            return Err(format!(
                "holder: a name of up to {MAX_HOLDER_NAME} characters"
            ));
        }
        if !self.marks.contains_key(holder) && self.marks.len() >= MAX_HOLDERS && how != "remove" {
            return Err(format!("at most {MAX_HOLDERS} holders"));
        }
        // (An alias marks the item it answers as.)
        let known: Vec<String> = ids
            .iter()
            .map(|id| self.resolve(id))
            .filter(|id| self.items.contains_key(*id) || self.trash.contains_key(*id))
            .map(str::to_owned)
            .collect();
        // Checked before the holder is made (a refused request left an
        // empty holder, and 256 of them shut real holders out).
        let room = {
            let empty = BTreeSet::new();
            let set = self.marks.get(holder).unwrap_or(&empty);
            set.len() + known.iter().filter(|i| !set.contains(*i)).count() <= MAX_MARKS
        };
        match how {
            "set" if known.len() > MAX_MARKS => {
                return Err(format!("at most {MAX_MARKS} marks a holder"));
            }
            "add" if !room => return Err(format!("at most {MAX_MARKS} marks a holder")),
            "set" | "add" | "remove" => {}
            _ => return Err("how: set, add or remove".into()),
        }
        let set = self.marks.entry(holder.to_owned()).or_default();
        match how {
            "set" => *set = known.into_iter().collect(),
            "add" => set.extend(known),
            _ => {
                for id in ids {
                    set.remove(id);
                }
                for id in &known {
                    set.remove(id);
                }
            }
        }
        let n = set.len();
        if n == 0 {
            self.marks.remove(holder);
        }
        Ok(n)
    }

    /// The items `holder` holds in use (by id, in order); none: not a holder.
    pub fn marked_by(&self, holder: &str) -> Vec<String> {
        self.marks
            .get(holder)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The file of library path `path`: in the library's folder, or (`@NAME/…`) in an
    /// indexed folder.
    pub fn full(&self, path: &str) -> Option<PathBuf> {
        match path.strip_prefix('@') {
            Some(rest) => {
                let (name, rel) = rest.split_once('/')?;
                Some(self.roots.get(name)?.path.join(rel))
            }
            None => Some(self.dir.join(path)),
        }
    }

    /// Refused for entry `e`, a recording still being made ([`crate::recording::growing`]).
    pub(crate) fn not_growing(&self, e: &Entry) -> Result<(), String> {
        let growing = e.kind == crate::recording::KIND
            && self
                .full(&e.path)
                .is_some_and(|d| crate::recording::growing(&d));
        if growing {
            return Err(crate::recording::GROWING.into());
        }
        Ok(())
    }

    /// Where folder `folder` is (its place on disk, its library path): the library's own
    /// (made safe), or `@NAME/…` in an indexed folder with its write switch on. Never in a
    /// recording's folder (its files are the recording's own).
    pub(crate) fn folder_place(&self, folder: &str) -> Result<(PathBuf, String), String> {
        use super::server::{FOLDER_RULE, safe_folder};
        let folder = folder.trim_start_matches('/');
        let Some(rest) = folder.strip_prefix('@') else {
            let f = safe_folder(folder).ok_or(FOLDER_RULE)?;
            // (A recording is a folder directly in `Recordings/`: that one, or one in it.)
            let mut parts = f.splitn(3, '/');
            if parts.next() == Some(crate::recording::FOLDER)
                && let Some(n) = parts.next()
                && crate::recording::is_recording(&self.dir.join(crate::recording::FOLDER).join(n))
            {
                return Err("folder: inside a recording (its files are its own)".into());
            }
            return Ok((self.dir.join(&f), f));
        };
        let (n, sub) = rest.split_once('/').unwrap_or((rest, ""));
        let r = self
            .roots
            .get(n)
            .ok_or_else(|| format!("no indexed folder {n}"))?;
        if !r.write {
            return Err(READ_ONLY_SHARE.into());
        }
        let sub = safe_folder(sub).ok_or(FOLDER_RULE)?;
        let lib = if sub.is_empty() {
            format!("@{n}")
        } else {
            format!("@{n}/{sub}")
        };
        Ok((r.path.join(&sub), lib))
    }

    /// Sets indexed folder `name`'s switches (those given): `write` (the library may
    /// move, delete, merge and upload there) and `all_files` (every file an item, not
    /// only media; looked at again at once). Whether the folder needs looking at again.
    pub fn set_share(
        &mut self,
        name: &str,
        write: Option<bool>,
        all_files: Option<bool>,
    ) -> Result<bool, String> {
        let r = self.roots.get_mut(name).ok_or("no such indexed folder")?;
        if let Some(w) = write {
            r.write = w;
        }
        let rescan = all_files.is_some_and(|a| a != r.all_files);
        if let Some(a) = all_files {
            r.all_files = a;
        }
        Ok(rescan)
    }

    /// The folders indexed in place, by name.
    pub fn roots(&self) -> &BTreeMap<String, Root> {
        &self.roots
    }

    /// Indexes the folder `path` (a NAS share, a full path) in place as `name`: its files
    /// get ids and SHA-256s like any item, listed as `@NAME/…`, never moved, uploaded into
    /// or deleted by the library (read-only). Looked at at the next rescan.
    pub fn add_root(&mut self, name: &str, path: &Path) -> Result<(), String> {
        if !root_name_ok(name) {
            return Err("name: 1–32 letters, digits, - or _".into());
        }
        if !path.is_absolute() || !path.is_dir() {
            return Err(format!("{}: not a folder (a full path)", path.display()));
        }
        if path.starts_with(&self.dir) || self.dir.starts_with(path) {
            return Err("an indexed folder can't hold the library or be inside it".into());
        }
        self.roots.insert(
            name.to_owned(),
            Root {
                path: path.to_owned(),
                ..Default::default()
            },
        );
        Ok(())
    }

    /// Stops indexing folder `name`: its items leave the catalog (their files untouched).
    pub fn remove_root(&mut self, name: &str) -> Result<(), String> {
        self.roots.remove(name).ok_or("no such indexed folder")?;
        self.shares.borrow_mut().remove(name);
        let prefix = format!("@{name}/");
        let gone: Vec<String> = self
            .items
            .values()
            .filter(|e| e.path.starts_with(&prefix))
            .map(|e| e.id.clone())
            .collect();
        for id in gone {
            self.take(&id);
            self.note("removed", &id);
        }
        Ok(())
    }

    /// Days a deleted item stays in the trash.
    pub fn trash_days(&self) -> u64 {
        if self.trash_days == 0 {
            TRASH_DAYS
        } else {
            self.trash_days
        }
    }

    /// Sets how long deleted items stay in the trash (1–365 days).
    pub fn set_trash_days(&mut self, days: u64) -> Result<(), String> {
        if !(1..=365).contains(&days) {
            return Err("trash days: 1 to 365".into());
        }
        self.trash_days = days;
        Ok(())
    }

    /// The sync's size limit in MB (1 MB = 1 MiB; 0: none): a file bigger than this isn't
    /// copied to other campuses on its own, only when asked for there ([`crate::sync`]).
    pub fn sync_max_mb(&self) -> u64 {
        self.sync_max_mb.unwrap_or(SYNC_MAX_MB)
    }

    /// Sets the sync's size limit (0: none, else 1 to [`SYNC_MAX_MB_MOST`] MB). Copies
    /// already made stay; a higher one lets the next pass copy what it now allows.
    pub fn set_sync_max_mb(&mut self, mb: u64) -> Result<(), String> {
        if mb > SYNC_MAX_MB_MOST {
            return Err(format!(
                "sync_max_mb: 0 (no limit) or 1 to {SYNC_MAX_MB_MOST}"
            ));
        }
        self.sync_max_mb = Some(mb);
        Ok(())
    }

    /// Whether a file of `size` bytes is over the sync's size limit.
    pub fn too_big_to_sync(&self, size: u64) -> bool {
        let mb = self.sync_max_mb();
        mb != 0 && size > mb.saturating_mul(1 << 20)
    }

    /// The preview copies' settings ([`crate::proxy`]).
    pub fn previews(&self) -> crate::proxy::Previews {
        self.previews
    }

    /// Changes the preview copies' settings: those `v` gives (`{"on"?, "height"?,
    /// "kbps"?}`), checked ([`crate::proxy::Previews::with`]).
    pub fn set_previews(&mut self, v: &Value) -> Result<(), String> {
        self.previews = self.previews.with(v)?;
        Ok(())
    }

    /// Deletes item `id` (by `by`) into the trash: refused while anyone holds it in use
    /// (named in the error; [`delete_in_use`](Self::delete_in_use) overrides that).
    pub fn delete(&mut self, id: &str, by: &str) -> Result<(), String> {
        let id = &self.resolve(id).to_owned();
        let holders = self.holders(id);
        if !holders.is_empty() {
            return Err(format!(
                "in use by {} (deleting it anyway needs its name typed back)",
                holders.join(", ")
            ));
        }
        self.move_to_trash(id, by, "removed")?;
        crate::filekinds::after_delete(self, id, by);
        Ok(())
    }

    /// Deletes item `id` although it is held in use (overriding
    /// needs a verification): `confirm` must be the item's file name or its id, typed
    /// back. Into the trash like any delete (restorable, still marked); its holders see
    /// `removed_in_use`. The holders overridden, for the audit.
    pub fn delete_in_use(
        &mut self,
        id: &str,
        by: &str,
        confirm: &str,
    ) -> Result<Vec<String>, String> {
        let id = &self.resolve(id).to_owned();
        let e = self.items.get(id).ok_or("no such item")?;
        let name = e.path.rsplit('/').next().unwrap_or(&e.path);
        let typed = confirm.trim();
        if typed.is_empty() || (typed != name && typed != id) {
            return Err(format!(
                "to delete an item in use, type its name ({name}) or id back"
            ));
        }
        let holders = self.holders(id);
        let kind = if holders.is_empty() {
            "removed"
        } else {
            "removed_in_use"
        };
        self.move_to_trash(id, by, kind)?;
        crate::filekinds::after_delete(self, id, by);
        Ok(holders)
    }

    pub(crate) fn move_to_trash(
        &mut self,
        id: &str,
        by: &str,
        kind: &'static str,
    ) -> Result<(), String> {
        let e = self.items.get(id).cloned().ok_or("no such item")?;
        if !self.may_write(&e.path) {
            return Err(READ_ONLY_SHARE.to_owned() + ": delete it there");
        }
        self.not_growing(&e)?;
        let into = self.trash_dir_of(&e.path).join(id);
        std::fs::create_dir_all(&into).map_err(|x| x.to_string())?;
        let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
        let from = self.full(&e.path).ok_or("no such folder")?;
        crate::merge::move_file(&from, &into.join(name)).map_err(|x| x.to_string())?;
        self.take(id);
        self.trash.insert(
            id.to_owned(),
            Trashed {
                entry: e,
                at: idn_common::epoch::secs(),
                by: by.to_owned(),
                merged: None,
            },
        );
        self.note(kind, id);
        Ok(())
    }

    /// Keeps `was` (an item's or set's JSON as kept) as the version an overwrite of `of`
    /// by `by` replaced: its id.
    pub(crate) fn keep_replaced(&mut self, what: &str, of: &str, was: Value, by: &str) -> String {
        let id = new_id();
        self.replaced.insert(
            id.clone(),
            Replaced {
                id: id.clone(),
                what: what.to_owned(),
                of: of.to_owned(),
                was,
                at: idn_common::epoch::secs(),
                by: by.to_owned(),
            },
        );
        id
    }

    /// The versions overwrites replaced (of `of` only, when given), newest first.
    pub fn replaced(&self, of: Option<&str>) -> Vec<&Replaced> {
        let mut r: Vec<&Replaced> = self
            .replaced
            .values()
            .filter(|r| of.is_none_or(|o| r.of == o))
            .collect();
        r.sort_by_key(|r| std::cmp::Reverse(r.at));
        r
    }

    /// The trash, newest first.
    pub fn trash(&self) -> Vec<Trashed> {
        let mut t: Vec<Trashed> = self.trash.values().cloned().collect();
        t.sort_by_key(|x| std::cmp::Reverse(x.at));
        t
    }

    /// Puts item `id` back where it was (beside it, "NAME (2)", if that place is taken),
    /// with its id.
    pub fn restore(&mut self, id: &str) -> Result<Entry, String> {
        let t = self.trash.get(id).cloned().ok_or("not in the trash")?;
        // (An indexed folder's item goes back there while its write switch is on, else
        // into the library's own folder.)
        let path = self.put_back(&t)?;
        let mut e = t.entry;
        e.path = path;
        self.trash.remove(id);
        self.put(e.clone());
        self.note("added", id);
        crate::filekinds::after_restore(self, id, t.at, &t.by);
        Ok(e)
    }

    /// Trash older than [`trash_days`](Self::trash_days) removed for good.
    pub fn purge_trash(&mut self) {
        let old = idn_common::epoch::secs().saturating_sub(self.trash_days() * 86_400);
        let ids: Vec<(String, PathBuf)> = self
            .trash
            .iter()
            .filter(|(_, t)| t.at < old)
            .map(|(id, t)| (id.clone(), self.trashed_at(&t.entry.path, id)))
            .collect();
        for (id, dir) in ids {
            let _ = std::fs::remove_dir_all(dir);
            self.trash.remove(&id);
        }
        // (An item's bytes kept as a version go with it.)
        let files: Vec<String> = self
            .replaced
            .values()
            .filter(|r| r.at < old && r.file())
            .map(|r| r.id.clone())
            .collect();
        for id in files {
            self.drop_version_file(&id);
        }
        self.replaced.retain(|_, r| r.at >= old);
    }

    /// The bytes the library's items and trash take (items' bytes kept as versions count
    /// as trash).
    pub fn bytes(&self) -> u64 {
        // (Not the items whose file isn't on this machine: on-demand, they take no room.)
        self.items
            .values()
            .filter(|e| !e.away)
            .map(|e| e.size)
            .sum::<u64>()
            + self.trash.values().map(|t| t.entry.size).sum::<u64>()
            + self
                .replaced
                .values()
                .filter(|r| r.file())
                .map(|r| r.was["size"].as_u64().unwrap_or(0))
                .sum::<u64>()
    }
}

/// What a look at the library's folders found ([`look`], [`Index::apply`]).
#[derive(Debug, Default)]
pub struct Look {
    /// Path → (size, time) of every media file.
    found: BTreeMap<String, (u64, u64)>,
    /// The library's folders.
    folders: Vec<String>,
    /// The recordings among `found`: folders, each one item ([`crate::recording`]).
    recordings: BTreeSet<String>,
    /// What was out of reach: a folder as `FOLDER/` (an indexed one `@NAME/`; the
    /// library's own as an empty path), a file as its path ([`out_of_reach`]).
    unreachable: Vec<String>,
}

/// Whether the item at `path` is in `u`, a part of the library out of reach ([`Look`]):
/// `u` itself, or under it when it is a folder.
fn out_of_reach(path: &str, u: &str) -> bool {
    path == u || ((u.is_empty() || u.ends_with('/')) && path.starts_with(u))
}

impl Look {
    /// The library's folders it found ("Sunday", "Backgrounds/Easter").
    pub fn folders(&self) -> &[String] {
        &self.folders
    }
}

/// Looks at the library's folder `dir` and its indexed folders `roots` (no index held:
/// a big folder or a slow share takes a while). None when the library's own folder is out
/// of reach (a drive not mounted yet): nothing changed then, not every item gone (their
/// ids and marks would be lost).
pub fn look(dir: &Path, roots: &BTreeMap<String, Root>) -> Option<Look> {
    if !dir.is_dir() {
        return None;
    }
    let mut l = Look::default();
    walk(
        dir,
        dir,
        &mut l.found,
        Some((&mut l.folders, &mut l.recordings)),
        "",
        &mut l.unreachable,
        crate::filekinds::OWN_FOLDER_ALL_FILES,
    );
    for (name, root) in roots {
        let all = root.all_files;
        let root = &root.path;
        // (One with nothing in it at all is taken for a share not mounted, an empty mount
        // point, rather than for every file deleted: its items are kept as they were.)
        if !root.is_dir() || empty_dir(root) {
            l.unreachable.push(format!("@{name}/"));
            continue;
        }
        let mut here = BTreeMap::new();
        let prefix = format!("@{name}/");
        walk(
            root,
            root,
            &mut here,
            None,
            &prefix,
            &mut l.unreachable,
            all,
        );
        l.found
            .extend(here.into_iter().map(|(p, v)| (format!("@{name}/{p}"), v)));
    }
    l.folders.sort();
    Some(l)
}

/// Whether `dir` is a folder with nothing in it.
pub(crate) fn empty_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none())
}

/// The index of the library at `dir` (its folder) as readable JSON, whatever form its
/// files keep it in: for backups, so a copy can be read without IDN. Read from its
/// files as they are (the library may be running: nothing is written).
pub fn readable_index(dir: &Path) -> io::Result<String> {
    // (A folder with no index is refused rather than shown as an empty one: most likely the
    // wrong folder was given.)
    if !dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{}: no such folder", dir.display()),
        ));
    }
    let meta = dir.join(META_DIR);
    let files = [
        INDEX_FILE,
        OLD_INDEX_FILE,
        journal::JOURNAL_FILE,
        journal::OLD_JOURNAL_FILE,
    ];
    if !files.iter().any(|f| meta.join(f).exists()) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{}: no library index here (looked for {}/{INDEX_FILE})",
                dir.display(),
                META_DIR
            ),
        ));
    }
    let ix = Index::load(dir)?;
    serde_json::to_string_pretty(&ix.snapshot()).map_err(io::Error::other)
}

/// What an indexed folder read-only to the library is refused with.
pub(crate) const READ_ONLY_SHARE: &str =
    "in an indexed folder read-only to the library (its write switch is off)";

/// The library path of file `to` put in folder `folder` (a library path, "" the top).
pub(crate) fn in_folder(folder: &str, to: &Path) -> String {
    let name = to.file_name().unwrap_or_default().to_string_lossy();
    if folder.is_empty() {
        name.into_owned()
    } else {
        format!("{folder}/{name}")
    }
}

/// `path` as a library path (`/` between folders), if inside `dir`.
pub fn rel(dir: &Path, path: &Path) -> Option<String> {
    let r = path.strip_prefix(dir).ok()?;
    let parts: Vec<String> = r
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// A free name for `name` in `folder`: itself, else "NAME (2).EXT", "NAME (3).EXT"…
pub fn free_place(folder: &Path, name: &str) -> PathBuf {
    let p = folder.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_owned(), format!(".{e}")),
        None => (name.to_owned(), String::new()),
    };
    (2..)
        .map(|n| folder.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .expect("a free name")
}

pub(crate) fn mtime_of(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// The library's files under `at` (shown names only; not the metadata folder; media only
/// unless `all_files`, [`crate::filekinds::taken`]): path → (size, time); its folders
/// and its recordings into `own` when given (the library's own folder: a recording, a
/// folder in `Recordings/` with a `session.json`, is one entry with its folder's bytes
/// and newest time, nothing in it looked at). (Links are not followed.)
/// What can't be read now goes into `unreachable`, each path after `prefix` ([`Look`]):
/// a folder that failed to list was taken as empty, and every item in it removed with
/// its id, for a share's error of a moment.
fn walk(
    root: &Path,
    at: &Path,
    out: &mut BTreeMap<String, (u64, u64)>,
    mut own: Option<(&mut Vec<String>, &mut BTreeSet<String>)>,
    prefix: &str,
    unreachable: &mut Vec<String>,
    all_files: bool,
) {
    let this = match rel(root, at) {
        Some(p) => format!("{prefix}{p}/"),
        None => prefix.to_owned(),
    };
    let Ok(rd) = std::fs::read_dir(at) else {
        unreachable.push(this);
        return;
    };
    for e in rd {
        let Ok(e) = e else {
            // (Which entry is unknown: the whole folder kept.)
            unreachable.push(this.clone());
            continue;
        };
        let name = e.file_name().to_string_lossy().into_owned();
        if !crate::filekinds::shown_name(&name) {
            continue;
        }
        let Ok(m) = e.metadata() else {
            // (A file or a folder: kept as either.)
            if let Some(p) = rel(root, &e.path()) {
                unreachable.push(format!("{prefix}{p}"));
                unreachable.push(format!("{prefix}{p}/"));
            }
            continue;
        };
        if m.is_dir() {
            if let Some((f, recs)) = own.as_mut()
                && let Some(p) = rel(root, &e.path())
            {
                if crate::recording::item_path(&p) && crate::recording::is_recording(&e.path()) {
                    match crate::recording::stat(&e.path()) {
                        Ok(st) => {
                            out.insert(p.clone(), st);
                        }
                        Err(_) => unreachable.push(p.clone()),
                    }
                    recs.insert(p);
                    continue;
                }
                f.push(p);
            }
            walk(
                root,
                &e.path(),
                out,
                own.as_mut().map(|(f, r)| (&mut **f, &mut **r)),
                prefix,
                unreachable,
                all_files,
            );
        } else if m.is_file()
            && crate::filekinds::taken(&name, all_files)
            && let Some(p) = rel(root, &e.path())
        {
            out.insert(p, (m.len(), mtime_of(&m)));
        }
    }
}

/// The SHA-256 of the file at `path` (64 hex digits), read at most `bytes_per_s` (0: as
/// fast as it goes): background hashing must not stall a disk others use.
pub fn sha256_of(path: &Path, bytes_per_s: u64) -> io::Result<String> {
    sha256_of_until(
        path,
        bytes_per_s,
        &std::sync::atomic::AtomicBool::new(false),
    )
}

/// [`sha256_of`], given up (`Interrupted`) once `stop` is set: the library stopping
/// doesn't wait for a big file's hash.
pub fn sha256_of_until(
    path: &Path,
    bytes_per_s: u64,
    stop: &std::sync::atomic::AtomicBool,
) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let start = std::time::Instant::now();
    let mut done = 0u64;
    loop {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        done += n as u64;
        if bytes_per_s > 0 {
            let due = std::time::Duration::from_secs_f64(done as f64 / bytes_per_s as f64);
            if let Some(wait) = due.checked_sub(start.elapsed()) {
                std::thread::sleep(wait.min(std::time::Duration::from_millis(200)));
            }
        }
    }
    Ok(idn_common::hex::hex(&h.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(t: &str) -> idn_common::testing::TempDir {
        idn_common::testing::TempDir::new(&format!("lib-index-{t}"))
    }

    #[test]
    fn ids_and_paths_from_files_stay_inside_the_library() {
        assert!(is_id("0123456789abcdef") && !is_id("../../..") && !is_id("/srv"));
        assert!(is_sha(&"a".repeat(64)) && !is_sha("../x"));
        for ok in [
            "a.mp4",
            "Sunday/Welcome.mp4",
            "@NAS/x/y.wav",
            "Sunday/a:b.mp4",
        ] {
            assert!(is_safe_path(ok), "{ok}");
        }
        for bad in [
            "",
            "/etc/shadow",
            "../x",
            "a/../../x",
            "a//b",
            "./a",
            "a\\..\\b",
            "a\0b",
        ] {
            assert!(!is_safe_path(bad), "{bad:?}");
        }
        // (A drive on Windows; a plain name elsewhere.)
        assert_eq!(is_safe_path("C:x"), !cfg!(windows));
        // An entry naming a place outside, or an id that isn't one: not taken.
        let e = |id: &str, path: &str| Entry::from_json(&json!({"id": id, "path": path}));
        assert!(e("0123456789abcdef", "a.mp4").is_some());
        assert!(e("/srv", "a.mp4").is_none() && e("0123456789abcdef", "/abs").is_none());
        let t = json!({"entry": {"id": "../..", "path": "x.mp4"}, "at": 0});
        assert!(Trashed::from_json(&t).is_none());
    }

    #[test]
    fn readable_index_refuses_a_folder_without_one() {
        let d = dir("readable");
        // No such folder, and a folder with no index: refused, nothing written.
        let e = readable_index(&d.join("nowhere")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        let e = readable_index(&d).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(!d.join(META_DIR).exists());
        // Once indexed, it reads.
        std::fs::write(d.join("a.mp4"), b"aaaa").unwrap();
        let mut ix = Index::open(&d);
        assert!(ix.rescan());
        ix.save().unwrap();
        let v: Value = serde_json::from_str(&readable_index(&d).unwrap()).unwrap();
        assert_eq!(v["items"].as_array().map(|a| a.len()), Some(1));
    }

    /// A file in the library's exports stays on this campus, as a recording does: known
    /// from its place, through a look and a reopen; elsewhere (a folder only named so
    /// lower down, or `Exports` as a file's name) a file may travel.
    #[test]
    fn exports_stay_on_this_campus() {
        assert!(in_exports("Exports/Sunday/main.wav") && in_exports("exports/x.wav"));
        for not in [
            "Exports",
            "Sunday/Exports/x.wav",
            "ExportsX/x.wav",
            "@NAS/Exports/x.wav",
        ] {
            assert!(!in_exports(not), "{not}");
        }
        let d = dir("exports");
        std::fs::create_dir_all(d.join("Exports/Sunday/stems")).unwrap();
        std::fs::write(d.join("Exports/Sunday/main.wav"), b"main").unwrap();
        std::fs::write(d.join("Exports/Sunday/stems/01 Kick.wav"), b"kick").unwrap();
        std::fs::write(d.join("Welcome.mp4"), b"welcome").unwrap();
        crate::recording::fake(&d, "Sunday", 480);
        let mut ix = Index::open(&d);
        assert!(ix.rescan());
        let only = |ix: &Index, p: &str| ix.by_path(p).unwrap().local_only();
        let check = |ix: &Index| {
            assert_eq!(ix.by_path("Exports/Sunday/main.wav").unwrap().kind, "sound");
            assert!(only(ix, "Exports/Sunday/main.wav"));
            assert!(only(ix, "Exports/Sunday/stems/01 Kick.wav"));
            assert!(only(ix, "Recordings/Sunday"));
            assert!(!only(ix, "Welcome.mp4"));
        };
        check(&ix);
        ix.save().unwrap();
        ix.rescan();
        check(&ix);
        drop(ix);
        let mut ix = Index::open(&d);
        ix.rescan();
        check(&ix);
    }

    #[test]
    fn ids_last_through_renames_and_moves() {
        let d = dir("ids");
        std::fs::write(d.join("a.mp4"), b"aaaa").unwrap();
        std::fs::create_dir_all(d.join("Sunday")).unwrap();
        let mut ix = Index::open(&d);
        assert!(ix.rescan());
        let id = ix.by_path("a.mp4").unwrap().id.clone();
        assert_eq!(id.len(), 16);
        // Moved and renamed: the same item.
        std::fs::rename(d.join("a.mp4"), d.join("Sunday/Welcome.mp4")).unwrap();
        assert!(ix.rescan());
        assert_eq!(ix.by_path("Sunday/Welcome.mp4").unwrap().id, id);
        assert!(ix.by_path("a.mp4").is_none());
        let (ch, next, missed) = ix.changes(0);
        assert!(!missed && next == ix.seq());
        assert_eq!(
            ch.iter().map(|c| c.kind).collect::<Vec<_>>(),
            ["added", "changed"]
        );
        // Saved and opened again: the same.
        ix.save().unwrap();
        let ix2 = Index::open(&d);
        assert_eq!(ix2.get(&id).unwrap().path, "Sunday/Welcome.mp4");
    }

    /// A file moved away and back after a look found it gone (out of the folder, or to a
    /// name the library doesn't take): the same item again, at its place, removed and
    /// added; also after the index was saved and opened between; not after the time kept.
    #[test]
    fn a_file_back_after_a_look_found_it_gone_keeps_its_id() {
        let d = dir("gone-back");
        std::fs::write(d.join("a.mp4"), b"aaaa").unwrap();
        let out = idn_common::testing::TempDir::new("lib-index-gone-out");
        let mut ix = Index::open(&d);
        assert!(ix.rescan());
        let id = ix.by_path("a.mp4").unwrap().id.clone();
        let away = || std::fs::rename(d.join("a.mp4"), out.join("a.mp4")).unwrap();
        let back = || std::fs::rename(out.join("a.mp4"), d.join("a.mp4")).unwrap();
        away();
        assert!(ix.rescan());
        assert!(ix.get(&id).is_none());
        back();
        assert!(ix.rescan());
        assert_eq!(ix.by_path("a.mp4").unwrap().id, id);
        let (ch, _, _) = ix.changes(0);
        assert_eq!(
            ch.iter().map(|c| c.kind).collect::<Vec<_>>(),
            ["added", "removed", "added"]
        );
        assert!(ch.iter().all(|c| c.id == id));
        // Saved and opened between the two looks: the same.
        away();
        assert!(ix.rescan());
        ix.save().unwrap();
        let mut ix = Index::open(&d);
        back();
        assert!(ix.rescan());
        assert_eq!(ix.by_path("a.mp4").unwrap().id, id);
        // Back at another name, same size and time: that item too.
        std::fs::rename(d.join("a.mp4"), d.join("a.txt-away")).unwrap();
        assert!(ix.rescan() || ix.get(&id).is_none());
        std::fs::rename(d.join("a.txt-away"), d.join("b.mp4")).unwrap();
        ix.rescan();
        assert_eq!(ix.by_path("b.mp4").unwrap().id, id);
        // Kept no longer: a new item.
        ix.set_gone_kept_s(1);
        away_b(&d, &out);
        assert!(ix.rescan());
        ix.gone.iter_mut().for_each(|(_, at)| *at = 0);
        std::fs::rename(out.join("b.mp4"), d.join("b.mp4")).unwrap();
        assert!(ix.rescan());
        assert_ne!(ix.by_path("b.mp4").unwrap().id, id);
    }

    fn away_b(d: &Path, out: &Path) {
        std::fs::rename(d.join("b.mp4"), out.join("b.mp4")).unwrap();
    }

    /// A file copied back with another time after its item went away: by its SHA-256,
    /// once worked out, that item again (the new id removed). A file rewritten in place
    /// to the same bytes as one gone stays itself.
    #[test]
    fn a_file_back_with_another_time_is_its_item_by_sha() {
        let d = dir("gone-sha");
        std::fs::write(d.join("a.mp4"), b"aaaa").unwrap();
        std::fs::write(d.join("keep.mp4"), b"kkkkkk").unwrap();
        let mut ix = Index::open(&d);
        assert!(ix.rescan());
        let a = ix.by_path("a.mp4").unwrap().clone();
        let keep = ix.by_path("keep.mp4").unwrap().id.clone();
        let sha = sha256_of(&d.join("a.mp4"), 0).unwrap();
        ix.set_sha(&a.id, (a.size, a.mtime), sha.clone());
        std::fs::remove_file(d.join("a.mp4")).unwrap();
        assert!(ix.rescan());
        // (Another time: a size the move match can't take.)
        std::fs::write(d.join("copy.mp4"), b"aaaa").unwrap();
        let f = std::fs::File::options()
            .write(true)
            .open(d.join("copy.mp4"))
            .unwrap();
        f.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
            .unwrap();
        drop(f);
        assert!(ix.rescan());
        let new = ix.by_path("copy.mp4").unwrap().clone();
        assert_ne!(new.id, a.id);
        ix.set_sha(&new.id, (new.size, new.mtime), sha.clone());
        assert_eq!(ix.by_path("copy.mp4").unwrap().id, a.id);
        assert!(ix.get(&new.id).is_none());
        assert_eq!(ix.by_sha(&sha).unwrap().id, a.id);
        // Rewritten in place to the bytes of one gone: itself still.
        std::fs::remove_file(d.join("copy.mp4")).unwrap();
        assert!(ix.rescan());
        std::fs::write(d.join("keep.mp4"), b"aaaa").unwrap();
        assert!(ix.rescan());
        let k = ix.by_path("keep.mp4").unwrap().clone();
        ix.set_sha(&k.id, (k.size, k.mtime), sha);
        assert_eq!(ix.by_path("keep.mp4").unwrap().id, keep);
    }

    /// A NAS share indexed in place: its files get ids (`@NAME/…`), read-only; a share
    /// down a moment keeps its items; removed, they leave.
    #[test]
    fn a_folder_is_indexed_in_place() {
        let d = dir("roots");
        let nas = dir("roots-nas");
        std::fs::create_dir_all(nas.join("Videos")).unwrap();
        std::fs::write(nas.join("Videos/Christmas.mp4"), b"xmas").unwrap();
        let mut ix = Index::open(&d);
        assert!(ix.add_root("bad name", &nas).is_err());
        assert!(ix.add_root("NAS", Path::new("relative")).is_err());
        ix.add_root("NAS", &nas).unwrap();
        ix.rescan();
        let e = ix.by_path("@NAS/Videos/Christmas.mp4").unwrap().clone();
        assert_eq!(ix.full(&e.path).unwrap(), nas.join("Videos/Christmas.mp4"));
        let err = ix.delete(&e.id, "x").unwrap_err();
        assert!(err.contains("indexed folder"), "{err}");
        assert!(nas.join("Videos/Christmas.mp4").exists());
        ix.save().unwrap();
        assert_eq!(Index::open(&d).roots().len(), 1);
        // Down a moment: kept.
        std::fs::rename(&nas, nas.with_extension("away")).unwrap();
        ix.rescan();
        assert!(ix.get(&e.id).is_some());
        std::fs::rename(nas.with_extension("away"), &nas).unwrap();
        ix.remove_root("NAS").unwrap();
        assert!(ix.get(&e.id).is_none());
        let _ = std::fs::remove_dir_all(&nas);
    }

    /// An index written by the release before the journal (one file, roots as paths, no
    /// kinds or revisions) is read as it is: its ids, trash, marks and folders kept.
    #[test]
    fn an_index_from_before_the_journal_keeps_its_ids() {
        let d = dir("old-format");
        let nas = dir("old-format-nas");
        std::fs::write(d.join("Welcome.mp4"), b"welcome").unwrap();
        std::fs::create_dir_all(d.join(META_DIR)).unwrap();
        let old = json!({
            "seq": 7, "trash_days": 14,
            "roots": {"NAS": nas.to_string_lossy()},
            "items": [{"id": "00112233aabbccdd", "path": "Welcome.mp4", "size": 7,
                "mtime": mtime_of(&std::fs::metadata(d.join("Welcome.mp4")).unwrap()),
                "sha256": null, "added": 1, "title": "Hello", "tags": ["a"]}],
            "trash": [{"entry": {"id": "99887766aabbccdd", "path": "Old.mp4", "size": 3,
                "mtime": 1, "sha256": null, "added": 1, "title": "", "tags": []},
                "at": 5, "by": "x"}],
            "marks": {"show-app": ["00112233aabbccdd"]},
        });
        std::fs::write(d.join(META_DIR).join("index.json"), old.to_string()).unwrap();
        // (And its JSON-lines journal: a tag added after the snapshot.)
        let mut later = old["items"][0].clone();
        later["tags"] = json!(["a", "b"]);
        std::fs::write(
            d.join(META_DIR).join(OLD_JOURNAL_FILE),
            format!("{}\n", json!({ "item": later })),
        )
        .unwrap();
        let mut ix = Index::open(&d);
        assert_eq!(ix.by_path("Welcome.mp4").unwrap().tags, ["a", "b"]);
        ix.rescan();
        let e = ix.by_path("Welcome.mp4").unwrap();
        assert_eq!(e.id, "00112233aabbccdd");
        assert_eq!(e.title, "Hello");
        assert_eq!(e.kind, "video");
        assert_eq!(ix.trash().len(), 1);
        assert_eq!(ix.holders("00112233aabbccdd"), ["show-app"]);
        assert_eq!(ix.roots()["NAS"].path, nas.to_path_buf());
        assert_eq!(ix.trash_days(), 14);
        // Written in the new form at the first write: the JSON kept beside, its journal
        // gone.
        ix.save().unwrap();
        let meta = d.join(META_DIR);
        assert!(meta.join(INDEX_FILE).is_file());
        assert!(!meta.join(OLD_INDEX_FILE).exists() && meta.join("index.json.old").is_file());
        assert!(!meta.join(OLD_JOURNAL_FILE).exists());
        let again = Index::open(&d);
        assert_eq!(again.by_path("Welcome.mp4").unwrap().id, "00112233aabbccdd");
        assert_eq!(again.by_path("Welcome.mp4").unwrap().tags, ["a", "b"]);
        assert_eq!(again.holders("00112233aabbccdd"), ["show-app"]);
        let _ = std::fs::remove_dir_all(&nas);
    }

    /// An indexed folder with its write switch on: its items move, go to the trash and
    /// come back there, and move into the library's own folder; off again: refused. Its
    /// `all_files` switch takes in every file at once.
    #[test]
    fn a_shares_switches_open_it_to_the_library() {
        let d = dir("share-write");
        let nas = dir("share-write-nas");
        std::fs::create_dir_all(nas.join("Videos")).unwrap();
        std::fs::write(nas.join("Videos/Easter.mp4"), b"easter").unwrap();
        std::fs::write(nas.join("Videos/notes.txt"), b"notes").unwrap();
        let mut ix = Index::open(&d);
        ix.add_root("NAS", &nas).unwrap();
        ix.rescan();
        let id = ix.by_path("@NAS/Videos/Easter.mp4").unwrap().id.clone();
        assert!(ix.by_path("@NAS/Videos/notes.txt").is_none());
        assert!(ix.folder_place("@NAS/Old").is_err());
        assert!(ix.set_share("Nope", Some(true), None).is_err());
        assert!(!ix.set_share("NAS", Some(true), None).unwrap());

        let e = ix.move_to(&id, "@NAS/Old", None).unwrap();
        assert_eq!(e.path, "@NAS/Old/Easter.mp4");
        assert!(nas.join("Old/Easter.mp4").exists());
        ix.delete(&id, "x").unwrap();
        assert!(!nas.join("Old/Easter.mp4").exists());
        let e = ix.restore(&id).unwrap();
        assert_eq!(e.path, "@NAS/Old/Easter.mp4");
        assert!(nas.join("Old/Easter.mp4").exists());
        let e = ix.move_to(&id, "Moved", None).unwrap();
        assert_eq!(e.path, "Moved/Easter.mp4");
        assert!(d.join("Moved/Easter.mp4").exists());
        let e = ix.move_to(&id, "@NAS", None).unwrap();
        assert_eq!(e.path, "@NAS/Easter.mp4");

        // Deleted while writing is on, then turned off: put back there only once it's on
        // again (not into the library's own folder behind the person's back).
        ix.delete(&id, "x").unwrap();
        ix.set_share("NAS", Some(false), None).unwrap();
        let err = ix.restore(&id).unwrap_err();
        assert!(err.contains("write switch"), "{err}");
        assert_eq!(ix.trash().len(), 1);
        ix.set_share("NAS", Some(true), None).unwrap();
        assert_eq!(ix.restore(&id).unwrap().path, "@NAS/Easter.mp4");

        assert!(ix.set_share("NAS", None, Some(true)).unwrap());
        ix.rescan();
        assert!(ix.by_path("@NAS/Videos/notes.txt").is_some());
        ix.save().unwrap();
        let again = Index::open(&d);
        assert!(again.roots()["NAS"].write && again.roots()["NAS"].all_files);

        ix.set_share("NAS", Some(false), None).unwrap();
        let err = ix.move_to(&id, "", None).unwrap_err();
        assert!(err.contains("write switch"), "{err}");
        assert!(ix.delete(&id, "x").is_err());
        let _ = std::fs::remove_dir_all(&nas);
    }

    /// A folder that fails to list for a moment (in the library, or in an indexed folder
    /// still there itself) keeps its items and their ids; one gone for good still loses
    /// them. (Unreadable by its permissions: as root, every folder reads, and nothing is
    /// shown.)
    #[cfg(unix)]
    #[test]
    fn a_folder_that_fails_to_list_keeps_its_items() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("unlisted");
        let nas = dir("unlisted-nas");
        std::fs::create_dir_all(d.join("Sunday")).unwrap();
        std::fs::write(d.join("Sunday/Welcome.mp4"), b"video").unwrap();
        std::fs::create_dir_all(nas.join("Videos")).unwrap();
        std::fs::write(nas.join("Videos/Christmas.mp4"), b"xmas").unwrap();
        let mut ix = Index::open(&d);
        ix.add_root("NAS", &nas).unwrap();
        ix.rescan();
        let ids: Vec<String> = ["Sunday/Welcome.mp4", "@NAS/Videos/Christmas.mp4"]
            .iter()
            .map(|p| ix.by_path(p).unwrap().id.clone())
            .collect();
        let seq = ix.seq();
        let lock = |p: &Path, mode| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        lock(&d.join("Sunday"), 0o000);
        lock(&nas.join("Videos"), 0o000);
        let changed = ix.rescan();
        lock(&d.join("Sunday"), 0o755);
        lock(&nas.join("Videos"), 0o755);
        assert!(!changed);
        for id in &ids {
            assert!(ix.get(id).is_some(), "{id} removed");
        }
        assert_eq!(ix.seq(), seq, "a change was told");
        // Listed again: the same items. Gone for good: removed.
        assert!(!ix.rescan());
        std::fs::remove_dir_all(d.join("Sunday")).unwrap();
        assert!(ix.rescan());
        assert!(ix.get(&ids[0]).is_none());
        assert!(ix.get(&ids[1]).is_some());
        let _ = std::fs::remove_dir_all(&nas);
    }

    #[test]
    fn marks_protect_and_the_trash_restores() {
        let d = dir("trash");
        std::fs::write(d.join("b.mp3"), b"bbbb").unwrap();
        let mut ix = Index::open(&d);
        ix.rescan();
        let id = ix.by_path("b.mp3").unwrap().id.clone();
        ix.mark("mylibrary", "set", std::slice::from_ref(&id))
            .unwrap();
        // Only ids of items here are kept (any id, without end).
        assert_eq!(
            ix.mark("mylibrary", "add", &["made-up".into(), id.clone()])
                .unwrap(),
            1
        );
        assert!(ix.mark("", "add", std::slice::from_ref(&id)).is_err());
        let e = ix.delete(&id, "Presenter").unwrap_err();
        assert!(e.contains("mylibrary"), "{e}");
        // Overriding needs the name (or id) typed back; the holders see it.
        assert!(ix.delete_in_use(&id, "Presenter", "wrong").is_err());
        let held = ix.delete_in_use(&id, "Presenter", "b.mp3").unwrap();
        assert_eq!(held, ["mylibrary"]);
        assert_eq!(ix.changes(0).0.last().unwrap().kind, "removed_in_use");
        ix.restore(&id).unwrap();
        ix.mark("mylibrary", "set", &[]).unwrap();
        ix.delete(&id, "Presenter").unwrap();
        assert!(!d.join("b.mp3").exists() && ix.get(&id).is_none());
        assert_eq!(ix.trash()[0].by, "Presenter");
        let back = ix.restore(&id).unwrap();
        assert_eq!(
            (back.id.as_str(), back.path.as_str()),
            (id.as_str(), "b.mp3")
        );
        assert!(d.join("b.mp3").exists());
        // The trash's length: adjustable, 1–365 days, kept.
        assert_eq!(ix.trash_days(), TRASH_DAYS);
        assert!(ix.set_trash_days(0).is_err() && ix.set_trash_days(400).is_err());
        ix.set_trash_days(7).unwrap();
        ix.save().unwrap();
        assert_eq!(Index::open(&d).trash_days(), 7);
        // The preview copies' settings: the defaults, changed in part and kept; refused
        // out of bounds.
        assert_eq!(ix.previews(), crate::proxy::Previews::default());
        assert!(ix.set_previews(&json!({"height": 4000})).is_err());
        ix.set_previews(&json!({"height": 720, "kbps": 2500}))
            .unwrap();
        ix.save().unwrap();
        let p = Index::open(&d).previews();
        assert_eq!((p.on, p.height, p.kbps), (true, 720, 2500));
        // The sync's size limit: 1 GB unless set, 0 none, refused past the most; kept.
        assert_eq!(ix.sync_max_mb(), SYNC_MAX_MB);
        assert!(ix.too_big_to_sync((SYNC_MAX_MB << 20) + 1));
        assert!(!ix.too_big_to_sync(SYNC_MAX_MB << 20));
        assert!(ix.set_sync_max_mb(SYNC_MAX_MB_MOST + 1).is_err());
        ix.set_sync_max_mb(0).unwrap();
        assert!(!ix.too_big_to_sync(u64::MAX));
        ix.set_sync_max_mb(5).unwrap();
        ix.save().unwrap();
        assert_eq!(Index::open(&d).sync_max_mb(), 5);
        // The library's folder out of reach (a drive not mounted yet): its items kept.
        let away = d.with_extension("away");
        std::fs::rename(&d, &away).unwrap();
        assert!(!ix.rescan());
        assert!(ix.get(&id).is_some());
        std::fs::rename(&away, &d).unwrap();
        let sha = sha256_of(&d.join("b.mp3"), 0).unwrap();
        assert_eq!(sha.len(), 64);
    }

    /// A title and tags kept in the index (and in its file); a move keeps the id, is
    /// refused while held unless the name is typed back, and stays inside the library.
    #[test]
    fn titles_tags_and_moves_keep_the_id() {
        let d = dir("move");
        std::fs::create_dir_all(d.join("Sunday")).unwrap();
        std::fs::write(d.join("Sunday/Welcome.mp4"), b"video").unwrap();
        std::fs::write(d.join("Welcome.mp4"), b"other").unwrap();
        let mut ix = Index::open(&d);
        ix.rescan();
        let id = ix.by_path("Sunday/Welcome.mp4").unwrap().id.clone();
        let e = ix
            .set_info(&id, " Welcome! ", &["intro".into(), " ".into()])
            .unwrap();
        assert_eq!(
            (e.title.as_str(), e.tags.clone()),
            ("Welcome!", vec!["intro".to_owned()])
        );
        assert!(ix.set_info("nope", "x", &[]).is_err());
        ix.save().unwrap();
        assert_eq!(Index::open(&d).get(&id).unwrap().tags, ["intro"]);
        ix.mark("show", "set", std::slice::from_ref(&id)).unwrap();
        assert!(ix.move_to(&id, "", None).unwrap_err().contains("show"));
        assert!(ix.move_to(&id, "", Some("wrong")).is_err());
        for bad in ["../x", "@NAS", "a/../../b"] {
            assert!(ix.move_to(&id, bad, Some("Welcome.mp4")).is_err(), "{bad}");
        }
        // Beside one of the same name: numbered; the id, title and tags kept.
        let e = ix.move_to(&id, "", Some("Welcome.mp4")).unwrap();
        assert_eq!(
            (e.id.as_str(), e.path.as_str()),
            (id.as_str(), "Welcome (2).mp4")
        );
        assert_eq!(e.title, "Welcome!");
        assert!(d.join("Welcome (2).mp4").is_file() && !d.join("Sunday/Welcome.mp4").exists());
        ix.mark("show", "set", &[]).unwrap();
        let e = ix.move_to(&id, "Archive/2026", None).unwrap();
        assert_eq!(e.path, "Archive/2026/Welcome (2).mp4");
        // The folder looked at again: the same item, not a new one.
        assert!(!ix.rescan());
        assert_eq!(ix.by_path("Archive/2026/Welcome (2).mp4").unwrap().id, id);
    }

    /// `by_path` and `by_sha` answer as a look through every item would, through hashes,
    /// copies, moves, rewrites, deletes and restores (kept in lookups
    /// instead of a scan).
    #[test]
    fn lookups_follow_every_change() {
        let d = dir("lookups");
        std::fs::write(d.join("a.mp4"), b"aaaa").unwrap();
        std::fs::write(d.join("b.mp4"), b"bbbb").unwrap();
        let mut ix = Index::open(&d);
        ix.rescan();
        let check = |ix: &Index| {
            for e in ix.items() {
                let first = ix.items().find(|x| x.path == e.path).map(|x| &x.id);
                assert_eq!(ix.by_path(&e.path).map(|x| &x.id), first, "{}", e.path);
                if let Some(sha) = &e.sha256 {
                    let first = ix
                        .items()
                        .find(|x| x.sha256.as_deref() == Some(sha))
                        .map(|x| &x.id);
                    assert_eq!(ix.by_sha(sha).map(|x| &x.id), first);
                }
            }
        };
        let a = ix.by_path("a.mp4").unwrap().clone();
        let b = ix.by_path("b.mp4").unwrap().id.clone();
        let sha = sha256_of(&d.join("a.mp4"), 0).unwrap();
        ix.set_sha(&a.id, (a.size, a.mtime), sha.clone());
        assert_eq!(ix.by_sha(&sha).unwrap().id, a.id);
        // A copy: its own item, the same SHA-256.
        std::fs::write(d.join("c.mp4"), b"aaaa").unwrap();
        let c = ix.add("c.mp4", sha.clone(), None).unwrap().id;
        assert_eq!(ix.by_sha(&sha).unwrap().id, a.id.clone().min(c.clone()));
        check(&ix);
        // Moved in the folder: found at its new place only, its SHA-256 kept.
        std::fs::create_dir_all(d.join("Sunday")).unwrap();
        std::fs::rename(d.join("a.mp4"), d.join("Sunday/a.mp4")).unwrap();
        assert!(ix.rescan());
        assert!(ix.by_path("a.mp4").is_none());
        assert_eq!(ix.by_path("Sunday/a.mp4").unwrap().id, a.id);
        check(&ix);
        // The copy rewritten: its SHA-256 dropped.
        std::fs::write(d.join("c.mp4"), b"cccccc").unwrap();
        assert!(ix.rescan());
        assert_eq!(ix.by_sha(&sha).unwrap().id, a.id);
        check(&ix);
        // Moved by the library; deleted and restored.
        ix.move_to(&b, "Archive", None).unwrap();
        assert!(ix.by_path("b.mp4").is_none());
        assert_eq!(ix.by_path("Archive/b.mp4").unwrap().id, b);
        ix.delete(&a.id, "Presenter").unwrap();
        assert!(ix.by_sha(&sha).is_none() && ix.by_path("Sunday/a.mp4").is_none());
        ix.restore(&a.id).unwrap();
        assert_eq!(ix.by_sha(&sha).unwrap().id, a.id);
        check(&ix);
        // Saved and opened again: the same.
        ix.save().unwrap();
        let ix2 = Index::open(&d);
        assert_eq!(ix2.by_path("Sunday/a.mp4").unwrap().id, a.id);
        check(&ix2);
    }

    /// A set's layout holds each of its entries, folders and media items once, whatever it
    /// was given: unknown ids and second places dropped, a gone folder's list and a loop of
    /// folders brought to the top, parents taken from the lists; the media items in each
    /// list follow `items`, and `items` is the layout's walk.
    #[test]
    fn a_sets_layout_holds_each_of_its_ids_once() {
        let id = |n: u32| format!("{n:016x}");
        let ids = |ns: &[u32]| ns.iter().map(|n| id(*n)).collect::<Vec<_>>();
        // Media items alone: the layout is the items.
        let mut s = Set {
            id: id(1),
            items: ids(&[10, 11, 12, 10]),
            ..Default::default()
        };
        s.settle();
        assert_eq!(s.items, ids(&[10, 11, 12]));
        assert_eq!(s.layout, BTreeMap::from([(String::new(), s.items.clone())]));

        for e in [20, 21] {
            s.entries.insert(
                id(e),
                SetEntry {
                    id: id(e),
                    kind: "show".into(),
                    name: "x".into(),
                    ..Default::default()
                },
            );
        }
        for f in [30, 31, 32] {
            s.folders.insert(
                id(f),
                SetFolder {
                    id: id(f),
                    name: "f".into(),
                    parent: Some(id(32)),
                    ..Default::default()
                },
            );
        }
        s.layout = BTreeMap::from([
            (String::new(), ids(&[20, 30, 99, 10])),
            (id(30), ids(&[11, 20])),
            // (A folder no longer there.)
            (id(40), ids(&[21, 12])),
            // (A loop: each in the other.)
            (id(31), ids(&[32])),
            (id(32), ids(&[31])),
        ]);
        s.settle();
        assert_eq!(s.layout[""], ids(&[20, 30, 10, 21, 12, 31]));
        assert_eq!(s.layout[&id(30)], ids(&[11]));
        assert_eq!(s.layout[&id(31)], ids(&[32]));
        assert!(s.layout[&id(32)].is_empty());
        assert!(!s.layout.contains_key(&id(40)));
        assert_eq!(s.folders[&id(30)].parent, None);
        assert_eq!(s.folders[&id(31)].parent, None);
        assert_eq!(s.folders[&id(32)].parent, Some(id(31)));
        assert_eq!(s.items, ids(&[11, 10, 12]));
        let all: Vec<&String> = s.layout.values().flatten().collect();
        let once: BTreeSet<&String> = all.iter().copied().collect();
        assert_eq!(all.len(), once.len());
        assert_eq!(all.len(), 2 + 3 + 3);

        // A new order of the items: the media items reorder in their places.
        s.items = ids(&[12, 10, 11]);
        s.settle();
        assert_eq!(s.layout[""], ids(&[20, 30, 12, 21, 10, 31]));
        assert_eq!(s.items, ids(&[11, 12, 10]));
        // A new layout: the items follow it.
        s.layout
            .insert(String::new(), ids(&[10, 20, 30, 12, 21, 31]));
        s.items_follow_layout();
        s.settle();
        assert_eq!(s.items, ids(&[10, 11, 12]));
        assert_eq!(s.layout[""], ids(&[10, 20, 30, 12, 21, 31]));
        // An item gone from `items` leaves the layout; one new goes to the top's end.
        s.items = ids(&[10, 11, 13]);
        s.settle();
        assert_eq!(s.layout[""], ids(&[10, 20, 30, 21, 31, 13]));
        assert_eq!(s.items, ids(&[10, 11, 13]));
        // A folder deep in levels: its depth and branch.
        assert_eq!((s.folder_depth(""), s.folder_depth(&id(32))), (0, 2));
        assert_eq!(s.folder_branch(&id(31)), vec![(id(31), 1), (id(32), 2)]);
        assert_eq!(s.list_of(&id(32)), Some(id(31).as_str()));

        // As kept and read back: the same.
        assert_eq!(Set::from_json(&s.to_json()).as_ref(), Some(&s));
        // A set kept before entries and folders: its items its whole layout.
        let old = json!({"id": id(2), "name": "Old", "parent": null, "holder": null,
            "items": ids(&[11, 10]), "children": [], "rights": null, "rev": 3});
        let o = Set::from_json(&old).unwrap();
        assert_eq!(o.layout, BTreeMap::from([(String::new(), ids(&[11, 10]))]));
        assert!(o.entries.is_empty() && o.folders.is_empty() && o.layout_by.is_none());
        let mut back = o.to_json();
        assert_eq!(back["layout"], json!({"": ids(&[11, 10])}));
        for k in [
            "entries",
            "folders",
            "layout",
            "layout_at",
            "placed",
            "ordered",
        ] {
            back.as_object_mut().unwrap().remove(k);
        }
        assert_eq!(back, old);
    }

    /// A set kept without its things' times (as before they were kept) takes its layout's
    /// for all of them; one stamped keeps its own through being kept and read back, and
    /// loses those of what is gone; [`Set::stamp_since`] stamps what moved and the lists
    /// whose order changed, nothing else.
    #[test]
    fn a_set_kept_without_times_takes_its_layouts() {
        let id = |n: u32| format!("{n:016x}");
        let ids = |ns: &[u32]| ns.iter().map(|n| id(*n)).collect::<Vec<_>>();
        let old = json!({"id": id(1), "name": "Old", "items": ids(&[10, 11]),
            "entries": [{"id": id(20), "kind": "show", "name": "x"}],
            "folders": [{"id": id(30), "name": "f"}],
            "layout": {"": ids(&[30, 10]), id(30): ids(&[20, 11])},
            "layout_at": 1234, "rev": 2});
        let mut s = Set::from_json(&old).unwrap();
        assert_eq!(s.placed.len(), 4);
        assert!(s.placed.values().all(|t| *t == 1234));
        assert_eq!(
            s.ordered,
            BTreeMap::from([(String::new(), 1234), (id(30), 1234)])
        );
        assert_eq!(s.folders[&id(30)].changed, 1234);
        assert_eq!(s.folder_changed_at(&id(30)), 1234);
        assert_eq!((s.placed_at(&id(99)), s.ordered_at(&id(99))), (1234, 1234));

        // Stamped one at a time: the layout's time the newest.
        s.set_placed(&id(20), 2000);
        s.set_ordered(&id(30), 1500);
        s.set_folder_changed(&id(30), 1800);
        assert_eq!(s.layout_at, 2000);
        assert!(s.time_now() > 2000);
        let back = Set::from_json(&s.to_json()).unwrap();
        assert_eq!(back, s);

        // What moved, and the lists whose order changed.
        let was = s.layout.clone();
        s.layout.insert(String::new(), ids(&[11, 30, 10]));
        s.layout.insert(id(30), ids(&[20]));
        s.items_follow_layout();
        s.settle();
        let st = s.stamp_since(&was, 3000);
        assert_eq!(st.moved, [id(11)]);
        assert!(st.ordered.is_empty(), "{:?}", st.ordered);
        assert!(st.any);
        assert_eq!((s.placed_at(&id(11)), s.placed_at(&id(10))), (3000, 1234));
        let was = s.layout.clone();
        s.layout.insert(String::new(), ids(&[30, 11, 10]));
        s.items_follow_layout();
        s.settle();
        let st = s.stamp_since(&was, 4000);
        assert!(st.moved.is_empty());
        assert_eq!(st.ordered, [String::new()]);
        assert_eq!((s.ordered_at(""), s.ordered_at(&id(30))), (4000, 1500));
        assert_eq!(s.layout_at, 4000);
        let same = s.layout.clone();
        let st = s.stamp_since(&same, 5000);
        assert!(!st.any && s.layout_at == 4000);

        // What is gone: its times with it.
        s.entries.clear();
        s.folders.clear();
        s.settle();
        assert_eq!(s.placed.keys().collect::<Vec<_>>(), [&id(10), &id(11)]);
        assert_eq!(s.ordered.keys().collect::<Vec<_>>(), [&String::new()]);
    }
}
