//! The library's index (media library v2, idn-extensions.md §E.12.11, 2026-11-22): every
//! item's lasting id, its place in the folder and its SHA-256; the changes as they happen
//! (so a program that was away catches up from where it was); the items programs hold in
//! use (they can't be deleted); and the trash. Kept in `.library/` ([`INDEX_FILE`]).
//!
//! An item keeps its id when it is renamed or moved: a file that appears where one went
//! away, with the same size and time (a move keeps both), is that item, when these (and
//! where several share them, the files' names) say which; its SHA-256 is checked
//! afterwards, and one with none yet is held to its file's first and last bytes
//! ([`Entry::ends`]). Files that can't be told apart so come in as new items, and each is the
//! item it was once its SHA-256 is known. Also when a file comes back after a look found
//! it gone (moved away by hand and back, a sync tool's or an editor's save by rename): an
//! item removed that way is kept aside for [`GONE_KEPT_S`], and a file that appears
//! meanwhile at its old path (or elsewhere under its name) with its size and time, or
//! later its SHA-256, is that item again. Ids are 16 hex digits, random.
//!
//! Written as a snapshot ([`INDEX_FILE`]) and a journal of changes beside it
//! ([`journal::JOURNAL_FILE`]), both CBOR records ([`cbor`]): a change writes a record, not
//! the whole index; the journal is folded into the snapshot now and then. Beside items: sets ([`Set`]), aliases (an id merged
//! into another answers as that one), and each item's kind, attachments, programs' data and
//! revision.

pub(crate) mod cbor;
mod journal;
mod set_map;
pub(crate) mod shared;

pub(crate) use journal::FolderNow;
pub use journal::{JOURNAL_FILE, OLD_JOURNAL_FILE};
pub(crate) use set_map::{Sets, Touch};
pub use shared::{LOCK_STALE, LOCK_WAIT};

use super::META_DIR;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

mod aside;
mod cloud;
mod expected;
mod forms;
pub(crate) mod late;
pub(crate) mod reach;
mod scan;
mod store;
mod trash;

#[cfg(test)]
pub(crate) use cloud::BOTH;
pub use cloud::OnDisk;
pub(crate) use cloud::{BY_SIZE, CLOUD, LOCAL, is_as_kept, object_key, objects_of};
pub use expected::ExpectedBack;
pub(crate) use expected::in_recording;
pub use forms::Stamped;
use forms::*;
pub(crate) use scan::look_until;
pub(crate) use scan::{Checked, END_BYTES, EndsOf, Righted, SoundBack};
pub use scan::{Look, look, sha256_of, sha256_of_until, sha256_paced};
pub use trash::PROTECTED;
pub(crate) use trash::is_object_of;
pub(crate) use trash::protected_refusal;

/// The index's file in the library's [`META_DIR`].
pub const INDEX_FILE: &str = "index.cbor";
/// Where an index was kept as JSON (read once, then kept beside as `index.json.old`).
pub const OLD_INDEX_FILE: &str = "index.json";
/// The trash folder in [`META_DIR`]: a deleted item's file, under its id.
pub const TRASH_DIR: &str = "trash";
/// Changes kept for catching up (an older place answers `missed`).
pub const CHANGES_KEPT: usize = 1000;
/// How long an item whose file went away is kept aside, to be that item again when its
/// file comes back (seconds; [`Index::set_gone_kept_s`]). One with a SHA-256 is kept longer,
/// while a file of its size is still to be read: that file may be it.
pub const GONE_KEPT_S: u64 = 24 * 3600;
/// How long an item expected back from a copy (a restore under way) is kept at least:
/// a large library over a slow line takes days.
pub const EXPECTED_KEPT_S: u64 = 30 * 24 * 3600;
/// At most this many items kept aside so (the oldest let go first; those expected back
/// from a copy of the library beside them, [`Index::expect_back`]). Those waited for by a
/// file still to be read are counted apart.
pub const GONE_KEPT_MAX: usize = 10_000;
/// How long a deleted item stays in the trash, unless the library says otherwise
/// ([`Index::set_trash_days`], 1–365).
pub const TRASH_DAYS: u64 = 30;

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
    /// (sets, backup, delete and restore), with its `role` there (`subtitle`).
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
    /// known. What the archive rule counts as its last read ([`crate::archive`]).
    pub used: u64,
    /// Its bytes are kept in the library's bucket, not in its folder ([`crate::archive`]):
    /// when, and the object's key.
    pub archived: Option<Archived>,
    /// Its bytes are in the library's bucket too, the same as its file's here: where, when they
    /// were sent, and the file as it was sent ([`Archived::files`], an item's own under the
    /// path ""). Never with `archived`, and never of other bytes than the item's: gone in the
    /// step that gives it others ([`Index::put`]), kept as a version then
    /// ([`Replaced::in_store`]). While its file has only another time, whether it has other
    /// bytes waits for it to be read (`unsettled`).
    pub copy: Option<Archived>,
    /// Never archived by the rule ([`crate::archive`]).
    pub pinned: bool,
    /// Kept from deletes, replaces, merges and rules until unprotected: by whom, when.
    pub protected: Option<Protected>,
    /// Which item it is waits for its file's bytes to be read ([`Index::set_sha`]).
    /// Without a SHA-256: a look found its file new, and it may be an item kept aside. With
    /// one: it was taken for moved by its file's size and time, or its file, sent to the
    /// bucket, has another time now, and its SHA-256 is still to be checked.
    pub unsettled: bool,
    /// Its SHA-256 was read from the file at its path, not taken over with the item when
    /// that was told by size and time. Such an item whose file has other bytes at the same
    /// place was edited there ([`Index::put_right`]); without this the file may be another
    /// one. Never with `unsettled`.
    pub sha_here: bool,
    /// The SHA-256 of its file's first and last 64 KiB (a recording's: of its manifest's),
    /// while it has no SHA-256: a file that looks like it by size and time but has others is
    /// not it. Never says that two files are the same.
    pub ends: Option<String>,
}

/// Where an archived item's bytes are ([`Entry::archived`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Archived {
    /// When it was archived (Unix seconds).
    pub at: u64,
    /// The object's key in the library's bucket; a recording's: the first part of its
    /// files' keys (`KEY/FILE`).
    pub key: String,
    /// A recording's files whose bytes are in the bucket (its sound files), each as it was
    /// in its folder; none for any other item.
    pub files: Vec<ArchivedFile>,
    /// Copies in the bucket of what a recording can't be put together again without, and of
    /// what people made in it ([`crate::recording::kept_file`]: its manifest, markers, mix
    /// versions and edit lists), each as it was when it was last sent: with the sound, and again
    /// after a change ([`crate::archive::ArchiveSettings::small_files_after`]). The files themselves
    /// stay in its folder; these are put back when that folder is gone. None for any other
    /// item.
    pub small: Vec<ArchivedFile>,
    /// A recording's facts as the catalog listed them when it was archived (its tracks
    /// can't be read while they are away); `null` for any other item.
    pub facts: Value,
    /// Taken from a copy of the library ([`Index::expect_back`]): the library the copy was
    /// made of may still be there and have its own item at the same object, so this
    /// library never deletes it. Kept in every form the
    /// index is written in, so an item restored from a copy, copied and restored again
    /// is still one.
    pub from_copy: bool,
    /// How the objects were checked after they were sent: `sha256`, or the name of another
    /// checksum the store has of what it holds (`md5`, `sha1`), or `size`; "" not recorded
    /// (taken for `size`).
    pub verified: String,
    /// Of a copy ([`Entry::copy`]): the disk the item's file is on, as last seen there. `None`:
    /// not known (its file missing says nothing then).
    pub disk: Option<OnDisk>,
}

/// A file of an archived recording ([`Archived::files`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArchivedFile {
    /// Its path in the recording (`01 Vox.wav`).
    pub file: String,
    /// Bytes.
    pub size: u64,
    /// When it last changed (Unix seconds): put back so.
    pub mtime: u64,
    /// Its SHA-256 (64 hex digits).
    pub sha256: String,
}

/// Where the archive puts its objects: a storage location's id and the folder in it.
pub(crate) type ObjectPlace = (String, String);

/// An object of the archive that no item needs any more, waiting to be deleted
/// ([`crate::archive`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unneeded {
    pub(crate) key: String,
    /// Where it is: deleted there, wherever the archive is kept by then. `None`: noted while
    /// the library had no archive set; it is where the next one set is.
    pub(crate) place: Option<ObjectPlace>,
    /// The item it was being sent for, or was a copy of that was let go of on request, whose
    /// file was still here then: deleted only while
    /// that item has its bytes elsewhere ([`Index::has_its_bytes`]).
    pub(crate) item: Option<String>,
}

impl Unneeded {
    /// Its name in [`Index::unneeded`]: its place and its key.
    pub(crate) fn name(&self) -> String {
        let (location, folder) = self.place.clone().unwrap_or_default();
        format!("{location}\n{folder}\n{}", self.key)
    }

    fn to_json(&self) -> Value {
        let mut v = json!({"key": self.key});
        if let Some(id) = &self.item {
            v["item"] = json!(id);
        }
        if let Some((location, folder)) = &self.place {
            v["location"] = json!(location);
            v["folder"] = json!(folder);
        }
        v
    }

    fn from_json(v: &Value) -> Option<Unneeded> {
        let place = v["location"].as_str().map(|l| {
            let folder = v["folder"].as_str().unwrap_or("");
            (l.to_owned(), folder.to_owned())
        });
        Some(Unneeded {
            key: v["key"].as_str().filter(|k| !k.is_empty())?.to_owned(),
            place,
            item: v["item"].as_str().map(str::to_owned),
        })
    }
}

/// Who protected an item, and when ([`Entry::protected`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Protected {
    /// Who (a machine and its user, or a program on the library's machine).
    pub by: String,
    /// When (Unix seconds).
    pub at: u64,
    /// The machine's key fingerprint (never "") and the user, as asked over the site: who
    /// else than an administrator may unprotect it (`None`: nobody).
    pub(crate) who: Option<(String, String)>,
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
    /// Who made that change: `{"holder"?, "user"?}`.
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
    /// When it was last made or changed (Unix ms; 0 not known). Merges keep it as it was.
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
    /// The mount point it was under when last seen there (`None`: on the system's own disk,
    /// or not known): with nothing mounted there now, the folder isn't the share
    /// ([`Root::there`]).
    pub mount: Option<PathBuf>,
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
/// elsewhere), the bytes an item had, or a set, entries or a folder of a set deleted: kept for
/// the trash's days, so a wrong choice can be undone.
#[derive(Debug, Clone, PartialEq)]
pub struct Replaced {
    /// Its own id (16 hex digits).
    pub id: String,
    /// What it was a version of: `item`, `set`, `entry` (one of a set); or what was deleted:
    /// `set`, `entries`, `folder` ([`deleted`](Self::deleted)).
    pub what: String,
    /// That item's, set's or entry's id; of entries or a folder deleted, their set's.
    pub of: String,
    /// The item or set as it was ([`Entry`]'s or [`Set`]'s JSON as kept).
    pub was: Value,
    /// When it was replaced (Unix seconds), and by whom.
    pub at: u64,
    pub by: String,
    /// Where the count of the trash's age was when its days began ([`TrashAge`]); `None`: not
    /// begun, or its days go by `at` ([`by_count`](Self::by_count)).
    pub(crate) since: Option<u64>,
}

/// The time what is kept by it ([`Replaced::by_count`]) has been in the trash, counted while the
/// library is looked after: a clock that jumps, also while the library is closed, takes nothing
/// out of the trash early.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TrashAge {
    /// The clock when it was last counted (Unix seconds; 0: not yet).
    pub(crate) seen: u64,
    /// Seconds counted.
    pub(crate) counted: u64,
}

impl TrashAge {
    /// The longest between two counts that is taken for time gone by (a machine that was off
    /// for some days); more is taken for a clock set anew.
    const GAP_MOST_S: u64 = 8 * 86_400;

    /// The time since it was last counted added, the clock at `now`.
    pub(crate) fn count(&mut self, now: u64) {
        if self.seen != 0
            && let Some(gap) = now.checked_sub(self.seen)
            && gap <= Self::GAP_MOST_S
        {
            self.counted = self.counted.saturating_add(gap);
        }
        self.seen = now;
    }

    pub(crate) fn to_json(self) -> Value {
        json!({"seen": self.seen, "counted": self.counted})
    }

    pub(crate) fn from_json(v: &Value) -> TrashAge {
        TrashAge {
            seen: v["seen"].as_u64().unwrap_or(0),
            counted: v["counted"].as_u64().unwrap_or(0),
        }
    }
}

impl Replaced {
    pub(crate) fn to_json(&self) -> Value {
        let mut v = json!({"id": self.id, "what": self.what, "of": self.of, "was": self.was,
            "at": self.at, "by": self.by});
        if self.file() {
            v["file"] = json!(true);
            v["size"] = self.was["size"].clone();
        }
        if self.in_store() {
            v["in_store"] = json!(true);
            v["size"] = self.was["size"].clone();
        }
        if self.deleted() {
            v["deleted"] = json!(true);
        }
        if let Some(since) = self.since {
            v["since"] = json!(since);
        }
        v
    }

    /// Whether it is an item's bytes as they were sent to the library's bucket, the item's file
    /// having changed since: only the objects there have them.
    pub fn in_store(&self) -> bool {
        self.what == "item" && self.was["store"].is_object()
    }

    /// Whether it is a set, or entries or a folder of one, that was deleted, not replaced.
    pub fn deleted(&self) -> bool {
        matches!(self.what.as_str(), "set" | "entries" | "folder") && self.was["deleted"] == true
    }

    /// Where the bytes of one kept in the bucket are ([`in_store`](Self::in_store)): the
    /// objects, and the place they are in (`None`: kept while the library had no archive set).
    pub(crate) fn stored(&self) -> Option<(Archived, Option<ObjectPlace>)> {
        if !self.in_store() {
            return None;
        }
        let v = &self.was["store"];
        let place = v["location"].as_str().map(|l| {
            let folder = v["folder"].as_str().unwrap_or("");
            (l.to_owned(), folder.to_owned())
        });
        Some((Archived::from_json(v)?, place))
    }

    /// Whether its days in the trash are counted ([`TrashAge`]), not told by its date.
    pub(crate) fn by_count(&self) -> bool {
        self.in_store() || self.deleted()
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
            since: v["since"].as_u64(),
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
    /// Who could see the set then (`set_changed` only; `None`: anyone): by these an event
    /// of a set that is gone now is shown or not.
    pub(crate) rights: Option<Rights>,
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
/// What came of changing a holder's marks (`LibraryServer::marks`, `Library::marks`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marks {
    /// The marks the holder has now.
    pub count: usize,
    /// The ids asked for that the library has no item of (not in its trash either), as they
    /// were given: nothing was marked for them.
    pub unknown: Vec<String>,
}

/// A holder's name: at most this many bytes (as `LibraryServer::marks` has taken since
/// library v2).
pub const MAX_HOLDER_NAME: usize = 64;

/// The index.
#[derive(Debug, Default)]
pub struct Index {
    pub(crate) items: BTreeMap<String, Entry>,
    pub(crate) trash: BTreeMap<String, Trashed>,
    /// The archive's objects still to be deleted, by [`Unneeded::name`].
    pub(crate) unneeded: BTreeMap<String, Unneeded>,
    /// Versions overwrites replaced, by their own id ([`Replaced`]).
    pub(crate) replaced: BTreeMap<String, Replaced>,
    /// Holder → the ids it holds in use.
    pub(crate) marks: BTreeMap<String, BTreeSet<String>>,
    pub(crate) changes: VecDeque<Change>,
    pub(crate) seq: u64,
    pub(crate) dir: PathBuf,
    /// Days a deleted item stays in the trash (0 in a fresh index: [`TRASH_DAYS`]).
    pub(crate) trash_days: u64,
    /// How long what is kept by count has been in the trash.
    pub(crate) trash_age: TrashAge,
    /// The preview copies' settings (kept in the file only when not the defaults).
    pub(crate) previews: crate::proxy::Previews,
    /// Switchers' recordings are left out of the library's cloud backup (kept in the file
    /// only when they are).
    pub(crate) switcher_recordings_out: bool,
    /// Items whose files a look found gone, with when (Unix seconds), oldest first: one
    /// whose file comes back is that item again ([`GONE_KEPT_S`]). The flag: an item of a
    /// copy of the library, put here to come back with its file
    /// ([`Index::expect_back`]): at its own place only, and not counted in
    /// [`GONE_KEPT_MAX`].
    pub(crate) gone: VecDeque<(Entry, u64, bool)>,
    /// How long those are kept (0: [`GONE_KEPT_S`]).
    pub(crate) gone_kept_s: u64,
    /// Folders indexed in place (a NAS share), by name, with their switches: their
    /// items' paths `@NAME/…`.
    pub(crate) roots: BTreeMap<String, Root>,
    /// Those that didn't answer when last asked ([`reach::ask`]), those that weren't mounted
    /// then, and those whose own index is gone or can't be read: left as they are
    /// ([`Index::out`]; not kept in the file).
    pub(crate) silent: BTreeSet<String>,
    pub(crate) unmounted: BTreeSet<String>,
    pub(crate) lost: BTreeMap<String, reach::Lost>,
    /// The library's folders as last looked at (not kept in the file).
    pub(crate) folders: Vec<String>,
    /// The paths of the files still being written by their recorder, as last looked at
    /// ([`crate::recording::path_growing`]; not kept in the file).
    pub(crate) growing: BTreeSet<String>,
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
    /// Of an index kept on a share: the servers that may write there, each with the days it
    /// keeps the trash ([`Index::server_id`]). Empty in a library's own.
    pub(crate) servers: BTreeMap<String, u64>,
    /// What this server knows of the shares whose index is kept on them ([`shared`]).
    pub(crate) shares: std::cell::RefCell<BTreeMap<String, shared::ShareState>>,
    /// What the library's own files kept for a share ([`Index::owe`]) has reached the share
    /// since the last save: those files are to be written again, without it.
    pub(crate) owed_paid: std::cell::Cell<bool>,
    /// Files and folders copied to another disk for the change being made now
    /// ([`Index::with_copies`]).
    pub(crate) copies: std::cell::RefCell<Vec<crate::copies::Copied>>,
    /// What was given up on an indexed folder's disk, to be put right once it answers
    /// ([`Index::settle_late`]).
    pub(crate) late: std::cell::RefCell<late::LateSteps>,
    /// Those are read and written by the library's server with this index let go
    /// ([`Index::begin_reads`]), not as part of a change or a save.
    pub(crate) shares_apart: bool,
    /// Items the files record as not held here (written by older versions: their bytes
    /// were elsewhere), left out as the files were read; gone from them at the next write
    /// (not kept in the file).
    pub(crate) not_held: BTreeSet<String>,
    /// The sets' events (`set_changed`), the last [`SET_EVENTS_KEPT`], for catching up
    /// ([`Index::set_changes`]; not kept in the file).
    pub(crate) set_events: VecDeque<Change>,
    /// Every set event after this place is in `set_events` (the place at the open, or of
    /// the last one let go of).
    pub(crate) set_events_from: u64,
    /// Set once the library closes: a walk or a copy of files under way ends.
    pub(crate) stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Nothing is sent to the archive's bucket until they are let go on
    /// ([`crate::server::LibraryServer::archive_hold_uploads`]).
    pub(crate) uploads_held: bool,
    /// Where the archive puts its objects, once one was set (not kept in the file).
    pub(crate) archive_place: Option<ObjectPlace>,
    /// How many items are where, and each as counted ([`Index::recount`]; not kept in the
    /// file).
    pub(crate) totals: cloud::Totals,
    pub(crate) counted: HashMap<String, cloud::Counted>,
    /// How many items were found with their files here gone and a copy in the bucket since the
    /// library opened ([`crate::archive`] says it once).
    pub(crate) files_gone: u64,
    /// A restore puts files into the folder now: one that isn't there may still come, so no
    /// item in both places is taken for gone until it ends ([`Index::restore_over`]).
    pub(crate) restoring: bool,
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

/// A new library id: 16 hex digits, random (items, sets, entries put back).
pub(crate) fn new_id() -> String {
    idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
}

/// Whether `id` is one of the library's ids (16 hex digits, [`new_id`]). Every id read from
/// a file or a share is held to it: ids name files in the trash.
pub(crate) fn is_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `sha` is a SHA-256 in hex (64 digits): it names files on their way in.
pub(crate) fn is_sha(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `path` is a library path that stays inside its folder (`a/b.mp4`, or
/// `@NAME/a/b.mp4` in an indexed folder): no empty, `.` or `..` part, no backslash, no NUL,
/// not absolute, and on Windows no drive (`C:`; elsewhere a plain name): the rule every copy
/// and folder of IDN's goes by ([`idn_rclone::path::is_safe`]). Every path read from a file
/// or a share is held to it.
pub(crate) fn is_safe_path(path: &str) -> bool {
    idn_rclone::path::is_safe(path)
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
/// files): what is in it is listed as local only, as a recording is ([`Entry::local_only`]).
pub const EXPORTS: &str = "Exports";

/// Whether library path `path` is inside the library's [`EXPORTS`] folder (its name in
/// any case: the same folder on a system that ignores case).
pub fn in_exports(path: &str) -> bool {
    path.split_once('/')
        .is_some_and(|(top, rest)| top.eq_ignore_ascii_case(EXPORTS) && !rest.is_empty())
}

/// Whether `dir` is a folder with nothing in it.
pub(crate) fn empty_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none())
}

/// The index of the library at `dir` (its folder) as readable JSON, whatever form its
/// files keep it in: for backups, so a copy can be read without IDN. Read from its
/// files as they are (the library may be running: nothing is written). A recording (a
/// folder of files) is listed with its files here, `"files": [{"file", "size",
/// "mtime"}]`: a copy brought back from a store that keeps no file times gives them theirs
/// again ([`Index::expect_back`]). Of an archived one, those still in its folder (its sound
/// files are among what its `archived` says).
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
    let mut v = ix.snapshot();
    for e in v["items"].as_array_mut().into_iter().flatten() {
        if e["kind"] != crate::recording::KIND {
            continue;
        }
        let Some(at) = e["path"].as_str().and_then(|p| ix.full(p)) else {
            continue;
        };
        let files: Vec<Value> = crate::recording::files(&at)
            .into_iter()
            .filter_map(|(file, size)| {
                let m = std::fs::metadata(at.join(&file)).ok()?;
                Some(json!({"file": file, "size": size, "mtime": mtime_of(&m)}))
            })
            .collect();
        e["files"] = json!(files);
    }
    serde_json::to_string_pretty(&v).map_err(io::Error::other)
}

/// Whether the library whose [`readable_index`] is `text` leaves switchers' recordings out
/// of its cloud backup ([`Index::backup_switcher_recordings`] off).
pub fn switcher_recordings_left_out(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|v| v["backup_switcher_recordings"] == false)
}

/// The files that aren't in the library's folder on purpose, as their bytes are kept in the
/// library's bucket alone ([`crate::archive`]), of the library whose [`readable_index`] is
/// `text`: each one's path in the folder, its size and its time as it was there. A recording's
/// are its sound files (the others stay). None of an indexed folder (`@NAME/…`).
pub fn files_in_bucket(text: &str) -> Vec<(String, u64, u64)> {
    let v: Value = serde_json::from_str(text).unwrap_or_default();
    let mut out = Vec::new();
    for e in v["items"].as_array().into_iter().flatten() {
        let Some(path) = e["path"].as_str().filter(|p| !p.starts_with('@')) else {
            continue;
        };
        if !e["archived"].is_object() {
            continue;
        }
        let stat = |f: &Value| {
            let n = |k: &str| f[k].as_u64().unwrap_or(0);
            (n("size"), n("mtime"))
        };
        if e["kind"] == crate::recording::KIND {
            let files = e["archived"]["files"].as_array().into_iter().flatten();
            out.extend(files.filter_map(|f| {
                let (size, mtime) = stat(f);
                Some((format!("{path}/{}", f["file"].as_str()?), size, mtime))
            }));
        } else {
            let (size, mtime) = stat(e);
            out.push((path.to_owned(), size, mtime));
        }
    }
    out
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
    folder.join(idn_common::fsutil::free_name(name, |n| {
        folder.join(n).exists()
    }))
}

pub(crate) fn mtime_of(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests;
