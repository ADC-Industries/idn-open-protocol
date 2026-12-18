//! The site's media library (roadmap R.23, idn-extensions.md §E.12.11): one machine's
//! media folder (its IDN Node's, idn-node.md §N.26) offered to the site's machines over
//! the file channel (`channel/1`), so only they reach it. A program finds the library,
//! reads its catalog, and either fetches items to a folder of its own ahead of time (a
//! presentation program's playlist for today; resumed and checked) or plays one straight
//! off the library through a short-lived link that any player opens and seeks in. It can
//! also ask the library's machine to download a video for it (IDN Data, R.22) and fetch
//! it when done.
//!
//! ```no_run
//! use idn_library::Library;
//! use idn_open_protocol::node::Node;
//! use std::time::Duration;
//! # fn main() -> std::io::Result<()> {
//! let node = Node::connect("My presentation app")?;
//! let lib = Library::find(node.enrollment().clone(), Duration::from_secs(10))?;
//! let today = lib.catalog()?;
//! for item in today.items.iter().filter(|i| i.folder == "Sunday") {
//!     lib.fetch(&item.id, &std::path::Path::new("cache").join(&item.name()), &mut |_, _| {})?;
//! }
//! # Ok(())
//! # }
//! ```

pub mod cache;
pub mod filekinds;
pub mod index;
pub mod links;
pub mod merge;
pub mod proxy;
pub mod recording;
pub mod replace;
pub mod server;
pub mod sets;
pub mod stream;
pub mod sync;

pub use index::{FontNames, Replaced, Rights, Set, SetEntry, SetFolder};
pub use merge::Rev;
pub use proxy::{Previews, Proxy, proxy_file};
pub use server::Caller;

use idn_common::sync::{LockOk as _, RwLockOk as _};
use idn_open_protocol::channel::{Channel, ChannelConfig, Handler, PathSink, Reply};
use idn_open_protocol::trust::Enrollment;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// File ids of library items on the channel: `lib:` and the item's id.
pub const FILE_PREFIX: &str = "lib:";
/// File ids of items' preview copies on the channel: `libproxy:` and the item's id.
pub const PROXY_PREFIX: &str = "libproxy:";
/// The folder inside the library that holds its index, trash, uploads and what IDN Data
/// keeps about it (facts, thumbnails, preview copies, download requests); never an item.
pub const META_DIR: &str = ".library";
/// The facts file IDN Data writes in [`META_DIR`], by item id ([`read_meta`]).
pub const META_FILE: &str = "library.json";
/// How long a link to play an item directly lasts.
pub const LINK_LIFE: Duration = Duration::from_secs(12 * 3600);
/// How long a file put into a recording ([`Library::recording_put`], up to 16 MB) may take
/// to reach the library's machine and be written.
const PUT_WAIT: Duration = Duration::from_secs(60);

/// The channel's request types (§E.12.11).
pub mod kinds {
    /// `{}` → `{"name", "items", "version"}`: is this the library.
    pub const HELLO: &str = "idn.library.hello";
    /// `{"kinds"?}` → the [`Catalog`](super::Catalog) as JSON (only items of those kinds
    /// when given).
    pub const CATALOG: &str = "idn.library.catalog";
    /// An item's id → its thumbnail (JPEG). From a library a program serves itself, once
    /// it makes its own
    /// ([`LibraryServer::make_thumbnails`](crate::server::LibraryServer::make_thumbnails)).
    pub const THUMB: &str = "idn.library.thumb";
    /// An item's id → `{"url", "expires", "size"}`: a link to play its preview copy
    /// ([`proxy`](crate::proxy)), as [`LINK`]'s; an error when it has none (yet). From a
    /// library a program serves itself, making its copies
    /// ([`LibraryServer::make_previews`](crate::server::LibraryServer::make_previews)) or
    /// serving links ([`LibraryServer::serve_links`](crate::server::LibraryServer::serve_links)):
    /// `{"state": "ready", "size", "height"}`, with `"url"` and `"expires"` only while it
    /// serves links (else that program serves the copy itself).
    pub const PROXY: &str = "idn.library.proxy";
    /// An item's id → `{"url", "expires"}`: a link to play it directly.
    pub const LINK: &str = "idn.library.link";
    /// `{"url", "choice", "title", "folder"}` → `{"job"}`: download a video into the
    /// library.
    pub const DOWNLOAD: &str = "idn.library.download";
    /// A job's id → `{"state", "done", "total", "item", "error"}`.
    pub const JOB: &str = "idn.library.job";
    // Media library v2 (2026-11-22): lasting ids, changes, uploads, deletes, marks.
    /// `{"id"}` → one item as the catalog lists it.
    pub const ITEM: &str = "idn.library.item";
    /// `{"since", "wait_s", "kinds"?}` → `{"events": [{"seq", "kind", "id"}], "next",
    /// "missed"}` (`kinds`: only events of items of those kinds, and every event not about
    /// an item here now).
    pub const CHANGES: &str = "idn.library.changes";
    /// `{"name", "folder", "size"}` → `{"token", "file_id"}`; then the file pushed as
    /// `file_id`.
    pub const UPLOAD: &str = "idn.library.upload";
    /// `{"token"}` → `{"state", "done", "total", "item", "existing", "error"}`, and
    /// `"entry"` once an entry made or changed with the file is in.
    pub const UPLOAD_STATE: &str = "idn.library.upload_state";
    /// `{"id", "rev"?, "size", "overwrite"?}` → `{"token", "file_id"}`, then the file
    /// pushed as an upload's; or `{"id", "rev"?, "content": BASE64, "overwrite"?}` (at most
    /// [`MAX_INLINE_BYTES`](crate::index::MAX_INLINE_BYTES)) → the item: the item's new
    /// bytes, the old ones kept as a version ([`crate::replace`]).
    pub const REPLACE: &str = "idn.library.replace";
    /// `{"id", "by", "confirm"?, "reason"?, "rev"?, "overwrite"?}` → `{"ok", "overridden"}`
    /// (into the trash). `rev`: the item's revision the caller last saw; a newer one is
    /// refused with `changed_elsewhere {item}` unless `overwrite`.
    pub const DELETE: &str = "idn.library.delete";
    /// `{}` → `{"trash_days", "items": [{"id", "path", "size", "sha256", "at", "by",
    /// "holders", "merged"}]}` (`merged`: the id it was merged into, else `null`).
    pub const TRASH: &str = "idn.library.trash";
    /// `{"id", "as"?}` → `{"id", "path"}`: back from the trash. A copy merged into another
    /// needs `as`: `"new"` (a new id) or `"unmerge"` (its old id, sets and marks back).
    pub const RESTORE: &str = "idn.library.restore";
    /// `{"holder", "how": "set"|"add"|"remove", "ids"}` → `{"count"}`.
    pub const MARKS: &str = "idn.library.marks";
    /// `{}` → `{"library_bytes", "free_bytes", "total_bytes", "items", "trash",
    /// "trash_days", "keep_free", "previews", "sync_max_mb", "sync": {"on_demand",
    /// "synced", "local", "not_local", "pinned"}}`, and `"thumbnails": {"made_here": true,
    /// "error"?}` from a library a program serves itself that makes its thumbnails.
    pub const SPACE: &str = "idn.library.space";
    /// `{}` → the sync of chosen sets between campuses (`{"campus", "name",
    /// "index_in_hours", "folder", "place", "sets": [{"set", "mode", "last_pass",
    /// "passes", "to_send", "pending", "campuses": [{"id", "name", "last_seen",
    /// "last_news"}], "fetching", "failed", "needs_choice"}]}`; `passes` the passes of the
    /// set finished since the library started, `to_send` whether a change made here may
    /// not be sent yet, `pending` about how many; times in Unix ms: `last_pass` when this
    /// campus last finished a pass of the set, `last_news` when something new from that
    /// campus was last read here, both by this campus's clock; `last_seen` when that
    /// campus was last at the place, by its own clock, written at most every 15 minutes);
    /// `{"set", "mode":
    /// "both"|"publish"|"take"|"off"}` syncs a top-level set or stops; `{"name"?,
    /// "index_in_hours"?, "folder"?, "on_demand"?}` its options (administrators).
    pub const SYNC: &str = "idn.library.sync";
    /// `{}` → `{"sets": [{"set", "name", "campuses": [{"id", "name", "here"?}]}],
    /// "place"}`: the synced sets in the place, to choose one to take (a campus's `name`
    /// `null` until it has said it; this campus `"here": true`). `place` false: no place
    /// yet (a library that syncs nothing yet is given the site's cloud remote within a
    /// minute of asking: ask again).
    pub const SYNC_PLACE: &str = "idn.library.sync_place";
    /// `{"set"}` → `{"left": [{"id", "what": "item"|"set"|"entry"|"folder"|"set_item",
    /// "name", "at", "by", "everywhere": false}], "deleted": [{"id", "what", "name", "at",
    /// "by", "campus", "everywhere"}]}`: `left`, what this campus deleted in a synced set
    /// while deletes stay local, and the other campuses may still have ([`SYNC`] with
    /// `"rejoin": [ids]` takes them again); `deleted`, what sync deleted here, another
    /// campus's delete taken in (the last 500, oldest first, kept through a restart).
    pub const SYNC_LEFT: &str = "idn.library.sync_left";
    /// `{"id", "take": "theirs"|"mine"}` → the item as it is now: settles an item another
    /// campus changed while this one did too (`needs_choice`).
    pub const CHOOSE: &str = "idn.library.choose";
    /// `{"holder", "how": "set"|"add"|"remove", "ids"?, "sets"?, "kinds"?: {SET:
    /// [kinds]}}` → `{"count"}`: the items and sets `holder` keeps on this library's
    /// machine when it syncs on-demand (fetched ahead; a pinned set's items and the sets
    /// under it; for `kinds`, only the content of the entries of those kinds in the set
    /// and the sets under it). `{"holder", "how": "list"}` → `{"count", "ids", "sets",
    /// "kinds"}`.
    pub const PINS: &str = "idn.library.pins";
    /// `{"wait_s"?}` → the sync's state as [`SYNC`] answers it, once one index pass and
    /// one files pass that started after the ask have finished (not a viewer); an error
    /// when one failed, or none finished within `wait_s` (default 30, at most 600).
    pub const SYNC_NOW: &str = "idn.library.sync_now";
    /// `{"ids"}` → `{"fetching"}`: items here only as entries (`not_local`, `too_big` ones
    /// too) fetched now.
    pub const FETCH: &str = "idn.library.fetch";
    /// `{"ids"?, "set"?}` → `{"files", "bytes", "kept"}`: files of synced items let go of
    /// on this library's machine when it syncs on-demand (still listed, fetched again when
    /// pinned or asked for); `set` a synced set or one under it; neither given, every
    /// synced item. Never a pinned, asked for, held, not-in-the-place or arriving one
    /// (`kept`: those of the scope still here).
    pub const SYNC_LET_GO: &str = "idn.library.sync_let_go";
    /// `{"trash_days"?, "previews"?: {"on"?, "height"?, "kbps"?}, "sync_max_mb"?}` → the
    /// space and settings.
    pub const SETTINGS: &str = "idn.library.settings";
    /// `{"add": NAME, "path"}` / `{"remove": NAME}` / `{"share": NAME, "write"?,
    /// "all_files"?}` / `{}` → `{"roots": {NAME: path}, "shares": {NAME: {"path", "write",
    /// "all_files", "shared_index"}}}`: folders indexed in place (a NAS share; items
    /// `@NAME/…`; read-only to the library unless its `write` switch is on).
    pub const ROOTS: &str = "idn.library.roots";
    /// `{"id", "title", "tags", "rev"?, "overwrite"?}` → the item: its title ("" its
    /// file's name) and tags.
    pub const SET: &str = "idn.library.set";
    /// `{"id", "folder", "confirm"?, "rev"?, "overwrite"?}` → `{"id", "path"}`: moved, its
    /// id kept (an item held in use only with its name or id typed back).
    pub const MOVE: &str = "idn.library.move";
    // Sets, duplicates and merges, attachments, programs' data, fonts.
    /// `{}` → `{"sets": [set…], "top": [ids]}`; `{"id"}` → one set. `"kinds"`: only
    /// the entries of those kinds (and `"entries_all"`, how many it has). `"brief": true`:
    /// each set without `items`, `entries`, `folders` and `layout`, with `"counts":
    /// {"items", "entries", "folders", "kinds": {KIND: n}}`.
    pub const SETS: &str = "idn.library.sets";
    /// `{"name", "parent"?, "holder"?, "rights"?, "at"?}` → the set.
    pub const SET_MAKE: &str = "idn.library.set_make";
    /// `{"id", "holder"?, "rev"?, "overwrite"?, "name"?, "parent"?, "at"?, "rights"?,
    /// "new_holder"?}` → the set.
    pub const SET_CHANGE: &str = "idn.library.set_change";
    /// `{"id", "holder"?, "rev"?, "how": "set"|"add"|"remove"|"move", "ids", "at"?,
    /// "folder"?, "everywhere"?}` → the set (`folder`: where `add` puts new ones; else the
    /// set's top; `everywhere`: an item taken out of a synced set whose deletes stay
    /// local leaves it at every campus, not at this one only).
    pub const SET_ITEMS: &str = "idn.library.set_items";
    /// `{"id", "holder"?, "with_children"?}` → `{"deleted": [ids]}`.
    pub const SET_DELETE: &str = "idn.library.set_delete";
    // What a set holds beside media items: entries and folders (each request takes the
    // set as `"set"`, and `"holder"?`).
    /// `{"set", "kinds"?, "folder"?}` → `{"entries": [entry…]}`: in layout order (of those
    /// kinds; only those directly in that folder, "" the set's top). `{"ids": [..]}` (at
    /// most 1000, of any sets) → `{"entries": [entry + "set"], "missing": [ids]}`.
    pub const SET_ENTRIES: &str = "idn.library.set_entries";
    /// `{"set", "kind", "name", "item"?, "data"?, "folder"?, "at"?}` → the entry. With
    /// `"content": {"name", "folder"?, "base64"}` in place of `item` (here and in
    /// [`SET_ENTRY_CHANGE`]): its file and it in one step; `{"name", "folder"?, "size"}` →
    /// `{"token", "file_id"}`, the entry made once the pushed file is in
    /// ([`crate::replace`]).
    pub const SET_ENTRY_MAKE: &str = "idn.library.set_entry_make";
    /// `{"set", "id", "rev"?, "overwrite"?, "name"?, "kind"?, "item"?, "data"?, "folder"?,
    /// "at"?}` → the entry (`item` or `data` `null`: taken away; `folder`: moved there).
    pub const SET_ENTRY_CHANGE: &str = "idn.library.set_entry_change";
    /// `{"set", "ids"}` → `{"deleted": [ids]}` (their items stay in the library). With
    /// `"with_items": true` also `"trashed"`: the items no entry and no set holds then, put
    /// into the trash (`"kept": [{"id", "why"}]` those refused).
    pub const SET_ENTRY_DELETE: &str = "idn.library.set_entry_delete";
    /// `{"set", "id", "take": "first"|"second"}` → the entry: one of two entries kept
    /// twice (`id` either) chosen, under the first's id; the other kept as a version.
    /// (`"theirs"` is the first, `"mine"` the second.)
    pub const SET_ENTRY_CHOOSE: &str = "idn.library.set_entry_choose";
    /// `{"set", "name", "parent"?, "data"?, "at"?}` → the folder.
    pub const SET_FOLDER_MAKE: &str = "idn.library.set_folder_make";
    /// `{"set", "id", "name"?, "data"?}` → the folder (`data` `null`: taken away).
    pub const SET_FOLDER_CHANGE: &str = "idn.library.set_folder_change";
    /// `{"set", "id", "with_contents"?}` → `{"deleted": [ids], "removed": [ids]}`.
    pub const SET_FOLDER_DELETE: &str = "idn.library.set_folder_delete";
    /// `{"set", "move": [ids], "to", "at"?, "layout_at"?}` or `{"set", "folder", "order":
    /// [ids], "layout_at"?}` → the set, with `"replaced": {"at", "by", "folder"}` when it
    /// replaced that list's order given since `layout_at`.
    pub const SET_LAYOUT: &str = "idn.library.set_layout";
    /// `{"since", "set"?}` → `{"events": [..], "seq"}`: the sets' events after `since`
    /// (of that set only, when given), or `{"reset": true, "seq"}` when some are no longer
    /// kept (read the sets again).
    pub const SET_CHANGES: &str = "idn.library.set_changes";
    /// `{"prefer_holder"?, "kinds"?}` → `{"groups": [{"sha256", "suggest", "items"}],
    /// "unhashed"}`.
    pub const DUPLICATES: &str = "idn.library.duplicates";
    /// `{"keep", "drop": [ids], "by", "holder"?, "confirm"?}` → `{"merged": [ids],
    /// "refused": [{"id", "why"}]}`.
    pub const MERGE: &str = "idn.library.merge";
    /// `{"id", "to", "role"}` → the item: attached to another.
    pub const ATTACH: &str = "idn.library.attach";
    /// `{"id"}` → the item: its own again.
    pub const DETACH: &str = "idn.library.detach";
    /// `{"id", "holder", "data"}` → the item: a program's data on it (`null` removes it).
    pub const ITEM_DATA: &str = "idn.library.item_data";
    /// `{"family"?, "style"?}` → `{"items": [item…]}`: fonts.
    pub const FONTS: &str = "idn.library.fonts";
    /// `{"id", "kind", "rev"?}` → the item: what it is, said by a program (not guessed
    /// from its file's ending).
    pub const KIND: &str = "idn.library.kind";
    /// `{"of"?}` → `{"versions": [{"id", "what", "of", "at", "by", "was"}]}`, newest
    /// first: what overwrites replaced (`what`: `item` or `set`; `was`: it as it was), and
    /// what a choice between two entries kept twice left (`what`: `entry`, `of` the entry,
    /// `was` with its `"set"`), kept for the trash's days. A set's, or its entry's, only
    /// to those who may see the set.
    pub const REPLACED: &str = "idn.library.replaced";
    /// `{"id", "rev"?, "holder"?}` → the item or set as it is now, given back what version
    /// `id` had (an item its title, tags, kind and programs' data; a set its name, items,
    /// entries, folders, layout, rights and holder). What it replaces is kept as a version
    /// in turn.
    pub const REPLACED_RESTORE: &str = "idn.library.replaced_restore";
    // Recordings (a desk's multitrack, one item a folder; [`crate::recording`]).
    /// `{"id"}` → `{"id", "path", "recording", "files": [{"file", "bytes"}]}`: a
    /// recording's facts (as the catalog's item has them) and its files.
    pub const RECORDING: &str = "idn.library.recording";
    /// `{"id", "file"}` → `{"url", "expires", "size"}`: a link to play one file of a
    /// recording (its path in the recording, as [`RECORDING`] lists it), as [`LINK`]'s.
    pub const RECORDING_LINK: &str = "idn.library.recording_link";
    /// `{"id", "file"}`, a line end, then the file's bytes → `{"id", "file", "bytes"}`: a
    /// mix version (`mix.NAME.jsonl`) put into a recording, the only file a recording
    /// takes from outside ([`recording::put`]).
    pub const RECORDING_PUT: &str = "idn.library.recording_put";
    /// `{"id", "open": [names]}` → `{"held": [{"name", "by", "mine"}]}`: the edit lists
    /// of a recording the asking machine has open now (said again within
    /// [`recording::HOLD_FOR`] while it has; a list not named is let go), and every list
    /// held, by whom. A list another machine holds, or a desk on the library's own
    /// machine has open, is not taken: it answers `"mine": false`.
    pub const RECORDING_HOLD: &str = "idn.library.recording_hold";
}

/// What an item is, by its file's ending.
pub fn kind_of(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        // (MPEG-1/2, Blu-ray and DVD files, 3GP, Ogg video and Flash video too:
        // formats a host's users added before.)
        "mp4" | "mov" | "mkv" | "m4v" | "webm" | "avi" | "mxf" | "ts" | "mts" | "wmv" | "mpg"
        | "mpeg" | "m2v" | "m2ts" | "vob" | "3gp" | "3g2" | "ogv" | "flv" | "f4v" | "dv"
        | "asf" => "video",
        "jpg" | "jpeg" | "jfif" | "png" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "heic"
        | "heif" | "avif" | "tga" => "picture",
        "mp3" | "m4a" | "aac" | "wav" | "flac" | "ogg" | "opus" | "aif" | "aiff" | "wma"
        | "ac3" | "mka" | "caf" => "sound",
        _ => {
            return EXTRA_KINDS.read_ok().get(&ext).copied();
        }
    })
}

/// Endings a host added ([`take_endings`]).
static EXTRA_KINDS: std::sync::RwLock<BTreeMap<String, &'static str>> =
    std::sync::RwLock::new(BTreeMap::new());

/// Has every library in this program take files ending in each of `endings` as `kind`
/// (`"video"`, `"picture"` or `"sound"`), beside the endings it takes anyway
/// ([`kind_of`]): a host whose users bring other formats. An
/// ending is letters and digits, at most 8 (no dot); others, or another kind, are an
/// error and nothing is added.
pub fn take_endings(endings: &[&str], kind: &str) -> Result<(), String> {
    let kind: &'static str = match kind {
        "video" => "video",
        "picture" => "picture",
        "sound" => "sound",
        _ => return Err("kind: video, picture or sound".into()),
    };
    let ok =
        |e: &&str| !e.is_empty() && e.len() <= 8 && e.bytes().all(|b| b.is_ascii_alphanumeric());
    if let Some(bad) = endings.iter().find(|e| !ok(e)) {
        return Err(format!(
            "{bad:?}: an ending is letters and digits, at most 8"
        ));
    }
    let mut extra = EXTRA_KINDS.write_ok();
    for e in endings {
        extra.insert(e.to_ascii_lowercase(), kind);
    }
    Ok(())
}

/// An item attached to another ([`Item::attachments`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attachment {
    pub id: String,
    /// `subtitle`, `lyric-timing`, `colour-table`…
    pub role: String,
}

/// One item of the library.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Item {
    /// Its lasting id (16 hex digits): it stays through renames and moves.
    pub id: String,
    /// Its path in the library, with `/` between folders ("Sunday/Welcome.mp4").
    pub path: String,
    /// Its SHA-256 (64 hex digits), once the library worked it out (new big files take a
    /// while).
    pub sha256: Option<String>,
    /// What it is called (its file's name without the ending, unless given).
    pub title: String,
    /// `video`, `picture`, `sound`, `font`, `document`, `subtitle`, `package`, `other`,
    /// or `recording` (a desk's multitrack: a folder in `Recordings/`).
    pub kind: String,
    /// The item it goes with, and its role there (`subtitle`), if attached.
    pub attached_to: Option<String>,
    pub role: String,
    /// The items attached to it.
    pub attachments: Vec<Attachment>,
    /// Programs' own data on it, by holder.
    pub data: BTreeMap<String, Value>,
    /// Goes up with every change to it: a change sent with an older one is refused
    /// (`changed_elsewhere`) unless it says to overwrite.
    pub rev: u64,
    /// Ids merged into it: each answers as this item.
    pub aliases: Vec<String>,
    /// A font's names.
    pub font: Option<FontNames>,
    /// The folder it is in ("" at the top).
    pub folder: String,
    /// Bytes.
    pub size: u64,
    /// When the file last changed, Unix seconds.
    pub modified: u64,
    /// When it was last fetched or played from the library, Unix seconds (kept to the
    /// hour); 0 not known.
    pub used: u64,
    /// Its file isn't on the library's machine (yet): an item another campus shares whose
    /// bytes haven't come. Said as `"state": "not_local"` (else `"local"`).
    pub away: bool,
    /// Not here and over this library's sync size limit (`sync_max_mb`): its file is
    /// fetched only when pinned or asked for, never on its own.
    pub too_big: bool,
    /// It stays on this campus, never synced whatever set it is in: a recording, or a
    /// file in the library's `Exports/` ([`index::EXPORTS`]).
    pub local_only: bool,
    /// Seconds (video and sound), when known.
    pub duration: Option<f64>,
    /// The picture's width in pixels, when known.
    pub width: Option<u32>,
    /// The picture's height in pixels, when known.
    pub height: Option<u32>,
    /// The video's codec ("h264"), when known.
    pub codec: Option<String>,
    /// Whether the picture has an alpha channel, when known.
    pub alpha: Option<bool>,
    /// How many sound tracks it has, when known.
    pub audio_tracks: Option<u32>,
    /// Words to find it by ("intro", "Christmas").
    pub tags: Vec<String>,
    /// Whether it has a thumbnail ([`Library::thumbnail`]).
    pub thumb: bool,
    /// Its preview copy, for a video ([`Library::proxy_link`]); `None` when none is known.
    pub proxy: Option<Proxy>,
    /// A recording's facts ([`recording::facts`] without the markers list): its rate,
    /// tracks, length, size, format, how many markers, start and whether it is still
    /// being made (the markers themselves: [`Library::recording`]). `None` for any other
    /// item.
    pub recording: Option<Value>,
}

impl Item {
    /// Its file's name (from its path).
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// As the library sends it.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "path": self.path, "sha256": self.sha256,
            "title": self.title, "kind": self.kind, "folder": self.folder,
            "size": self.size, "modified": self.modified, "used": self.used,
            "state": if self.away { "not_local" } else { "local" },
            "too_big": self.too_big,
            "local_only": self.local_only,
            "duration": self.duration,
            "width": self.width, "height": self.height, "codec": self.codec,
            "alpha": self.alpha, "audio_tracks": self.audio_tracks,
            "tags": self.tags, "thumb": self.thumb, "proxy": self.proxy_json(),
            "attached_to": self.attached_to, "role": self.role,
            "attachments": self.attachments_json(), "data": self.data, "rev": self.rev,
            "aliases": self.aliases, "font": self.font_json(),
            "recording": self.recording,
        })
    }

    fn attachments_json(&self) -> Value {
        json!(
            self.attachments
                .iter()
                .map(|a| json!({"id": a.id, "role": a.role}))
                .collect::<Vec<_>>()
        )
    }

    fn proxy_json(&self) -> Value {
        self.proxy.as_ref().map_or(Value::Null, Proxy::to_json)
    }

    fn font_json(&self) -> Value {
        self.font.as_ref().map_or(
            Value::Null,
            |f| json!({"family": f.family, "style": f.style, "weight": f.weight}),
        )
    }

    /// As a program reads it.
    pub fn from_json(v: &Value) -> Option<Item> {
        let s = |k: &str| v[k].as_str().unwrap_or("").to_owned();
        Some(Item {
            attached_to: v["attached_to"].as_str().map(str::to_owned),
            role: s("role"),
            attachments: v["attachments"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| {
                    Some(Attachment {
                        id: a["id"].as_str()?.to_owned(),
                        role: a["role"].as_str().unwrap_or("").to_owned(),
                    })
                })
                .collect(),
            data: v["data"]
                .as_object()
                .map(|d| d.iter().map(|(k, x)| (k.clone(), x.clone())).collect())
                .unwrap_or_default(),
            rev: v["rev"].as_u64().unwrap_or(0),
            aliases: v["aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
            font: v["font"].as_object().map(|f| FontNames {
                family: f["family"].as_str().unwrap_or("").to_owned(),
                style: f["style"].as_str().unwrap_or("").to_owned(),
                weight: f["weight"].as_u64().unwrap_or(400).min(1000) as u16,
            }),
            id: v["id"].as_str()?.to_owned(),
            path: v["path"].as_str()?.to_owned(),
            sha256: v["sha256"].as_str().map(str::to_owned),
            title: s("title"),
            kind: s("kind"),
            folder: s("folder"),
            size: v["size"].as_u64().unwrap_or(0),
            modified: v["modified"].as_u64().unwrap_or(0),
            used: v["used"].as_u64().unwrap_or(0),
            away: v["state"] == "not_local",
            too_big: v["too_big"] == true,
            local_only: v["local_only"] == true,
            duration: v["duration"].as_f64(),
            width: v["width"].as_u64().map(|x| x as u32),
            height: v["height"].as_u64().map(|x| x as u32),
            codec: v["codec"].as_str().map(str::to_owned),
            alpha: v["alpha"].as_bool(),
            audio_tracks: v["audio_tracks"].as_u64().map(|x| x as u32),
            tags: v["tags"]
                .as_array()
                .map(|t| {
                    t.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            thumb: v["thumb"].as_bool().unwrap_or(false),
            proxy: Proxy::from_json(&v["proxy"]),
            recording: v["recording"].is_object().then(|| v["recording"].clone()),
        })
    }
}

/// What happened to an item or a set ([`Library::changes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Its place.
    pub seq: u64,
    /// `added`, `removed`, `changed`, or `removed_in_use` (deleted although held in use,
    /// confirmed by a person); `set_changed`, `merged`, `unmerged`, `data_changed`.
    pub kind: String,
    /// The item's id (a set's for `set_changed`).
    pub id: String,
    /// The event's other fields (`merged`: `{"into"}`; `set_changed`: `{"what", "rev",
    /// …}`; `data_changed`: `{"holder"}`), if any.
    pub detail: Option<Value>,
}

impl Change {
    /// An event as the feed sends it: `{"seq", "kind", "id"}`, its other fields the
    /// detail.
    pub(crate) fn from_event(e: &Value) -> Change {
        Change {
            seq: e["seq"].as_u64().unwrap_or(0),
            kind: e["kind"].as_str().unwrap_or("").to_owned(),
            id: e["id"].as_str().unwrap_or("").to_owned(),
            detail: e.as_object().and_then(|o| {
                let rest: serde_json::Map<String, Value> = o
                    .iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "seq" | "kind" | "id"))
                    .map(|(k, x)| (k.clone(), x.clone()))
                    .collect();
                (!rest.is_empty()).then_some(Value::Object(rest))
            }),
        }
    }
}

/// The library's contents.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Catalog {
    /// Goes up when anything in it changes (the place of the index's newest change).
    pub version: u64,
    /// The library machine's name.
    pub name: String,
    /// Every folder, by its path ("Sunday", "Backgrounds/Easter").
    pub folders: Vec<String>,
    /// Every item, by id.
    pub items: Vec<Item>,
}

impl Catalog {
    /// As the library sends it.
    pub fn to_json(&self) -> Value {
        json!({
            "version": self.version, "name": self.name, "folders": self.folders,
            "items": self.items.iter().map(Item::to_json).collect::<Vec<_>>(),
        })
    }

    /// As the library sends it, as text: [`Catalog::to_json`] written straight out (a
    /// large library's catalog is megabytes; no tree of values made first).
    pub fn to_json_text(&self) -> Vec<u8> {
        fn put<T: serde::Serialize + ?Sized>(out: &mut Vec<u8>, key: &str, v: &T, first: bool) {
            if !first {
                out.push(b',');
            }
            out.push(b'"');
            out.extend_from_slice(key.as_bytes());
            out.extend_from_slice(b"\":");
            // (Writing to a Vec doesn't fail; a float that isn't finite is written null.)
            let _ = serde_json::to_writer(&mut *out, v);
        }
        let mut out = Vec::with_capacity(64 + self.items.len() * 300);
        out.push(b'{');
        put(&mut out, "version", &self.version, true);
        put(&mut out, "name", &self.name, false);
        put(&mut out, "folders", &self.folders, false);
        out.extend_from_slice(b",\"items\":[");
        for (i, it) in self.items.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            out.push(b'{');
            put(&mut out, "id", &it.id, true);
            put(&mut out, "path", &it.path, false);
            put(&mut out, "sha256", &it.sha256, false);
            put(&mut out, "title", &it.title, false);
            put(&mut out, "kind", &it.kind, false);
            put(&mut out, "folder", &it.folder, false);
            put(&mut out, "size", &it.size, false);
            put(&mut out, "modified", &it.modified, false);
            put(&mut out, "used", &it.used, false);
            put(
                &mut out,
                "state",
                if it.away { "not_local" } else { "local" },
                false,
            );
            put(&mut out, "too_big", &it.too_big, false);
            put(&mut out, "local_only", &it.local_only, false);
            put(&mut out, "duration", &it.duration, false);
            put(&mut out, "width", &it.width, false);
            put(&mut out, "height", &it.height, false);
            put(&mut out, "codec", &it.codec, false);
            put(&mut out, "alpha", &it.alpha, false);
            put(&mut out, "audio_tracks", &it.audio_tracks, false);
            put(&mut out, "tags", &it.tags, false);
            put(&mut out, "thumb", &it.thumb, false);
            put(&mut out, "proxy", &it.proxy_json(), false);
            put(&mut out, "attached_to", &it.attached_to, false);
            put(&mut out, "role", &it.role, false);
            put(&mut out, "attachments", &it.attachments_json(), false);
            put(&mut out, "data", &it.data, false);
            put(&mut out, "rev", &it.rev, false);
            put(&mut out, "aliases", &it.aliases, false);
            put(&mut out, "font", &it.font_json(), false);
            put(&mut out, "recording", &it.recording, false);
            out.push(b'}');
        }
        out.extend_from_slice(b"]}");
        out
    }

    /// As a program reads it.
    pub fn from_json(v: &Value) -> Option<Catalog> {
        Some(Catalog {
            version: v["version"].as_u64().unwrap_or(0),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            folders: v["folders"]
                .as_array()?
                .iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
            items: v["items"]
                .as_array()?
                .iter()
                .filter_map(Item::from_json)
                .collect(),
        })
    }

    /// The item `id`.
    pub fn item(&self, id: &str) -> Option<&Item> {
        // (Sorted by id as the library sends it: found by halves; a list in another order
        // looked through.)
        match self.items.binary_search_by(|i| i.id.as_str().cmp(id)) {
            Ok(i) => Some(&self.items[i]),
            Err(_) => self.items.iter().find(|i| i.id == id),
        }
    }
}

/// A file or folder name the library shows ([`filekinds::shown_name`]: not hidden, not
/// the system's own, not a temp file or a partial download).
fn shown(name: &str) -> bool {
    filekinds::shown_name(name)
}

/// What IDN Data found of the item (`m`: its entry in [`META_FILE`]) taken in: only if
/// found for this very file (its size and time).
fn apply_meta(it: &mut Item, m: &Value) {
    if m.is_object()
        && m["size"].as_u64() == Some(it.size)
        && m["modified"].as_u64() == Some(it.modified)
    {
        it.duration = m["duration"].as_f64();
        it.width = m["width"].as_u64().map(|x| x as u32);
        it.height = m["height"].as_u64().map(|x| x as u32);
        it.codec = m["codec"].as_str().map(str::to_owned);
        it.alpha = m["alpha"].as_bool();
        it.audio_tracks = m["audio_tracks"].as_u64().map(|x| x as u32);
        it.thumb = m["thumb"].as_bool().unwrap_or(false);
        it.proxy = Proxy::from_json(&m["proxy"]);
    }
}

/// Whether `id` is a name that stays inside the library's folder on every system: parts
/// split by `/`, none empty, `..`, hidden or with `\\` or NUL, and on Windows no `:` (a
/// drive; Linux names may have one).
pub fn safe_name(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 1000
        && !id.contains(['\\', '\0'])
        && !(cfg!(windows) && id.contains(':'))
        && id
            .split('/')
            .all(|p| !p.is_empty() && p != ".." && shown(p))
}

/// A file name made safe to keep in a folder: no folders, nothing hidden or partial
/// (`.part`), nothing Windows refuses (`<>:"|?*`, controls: each made `_`; no trailing
/// dot or space; a device name such as `con.mp4` made `_con.mp4`), at most 200 bytes.
/// What is left passes [`idn_common::fsutil::safe_name`]; `None` when nothing is.
pub fn safe_file_name(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut bytes = 0;
    let s: String = base
        .chars()
        .map(|c| {
            if c.is_control() || r#"<>:"|?*"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        // (Bytes, not characters: 200 characters of most scripts were past the 255 bytes
        // a name may have on Linux, and the write failed.)
        .take_while(|c| {
            bytes += c.len_utf8();
            bytes <= 200
        })
        .collect();
    // (Dots and any spaces off the end together: one pass after the other could leave a
    // dot exposed, and the name was refused instead of cleaned.)
    let mut s = s
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_start()
        .to_owned();
    if idn_common::fsutil::windows_device(s.split('.').next().unwrap_or(&s)) {
        s.insert(0, '_');
    }
    (!s.is_empty() && shown(&s) && idn_common::fsutil::safe_name(&s)).then_some(s)
}

/// Where item `id`'s thumbnail is kept (IDN Data makes it, or a library a program serves
/// itself, [`server::LibraryServer::make_thumbnails`]; by its lasting id, so it goes with
/// the item when moved): `.library/thumbs/HASH.jpg`.
pub fn thumb_file(dir: &Path, id: &str) -> PathBuf {
    dir.join(META_DIR)
        .join("thumbs")
        .join(format!("{}.jpg", id_hash(id)))
}

/// The name an item's own files are kept by in [`META_DIR`] (its thumbnail, its preview
/// copy): its lasting id's SHA-256, the first 16 bytes in hex.
pub(crate) fn id_hash(id: &str) -> String {
    idn_common::hex::hex(&idn_open_protocol::hash::sha256(id.as_bytes())[..16])
}

/// A download a program asked the library for, as the library's machine tells it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Job {
    /// `queued`, `downloading`, `finishing`, `done`, `failed` or `cancelled`.
    pub state: String,
    /// Bytes fetched so far.
    pub done: u64,
    /// The download's size, when known.
    pub total: Option<u64>,
    /// When done: the item's id.
    pub item: Option<String>,
    /// Why it failed.
    pub error: Option<String>,
}

/// Answers nothing: a program's channel only reaches out.
struct Quiet;
impl Handler for Quiet {}

/// A library in the site ([`Library::list`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LibraryInfo {
    /// The library's own name: the one its host gave (`LibraryServer::open(dir, "MyLibrary")`),
    /// else its machine's.
    pub name: String,
    /// The machine serving it: its name in the site.
    pub machine: String,
    /// The machine serving it: its fingerprint ([`Library::find_on`]).
    pub fingerprint: String,
    /// How many items it has.
    pub items: u64,
    /// Media library v2 (lasting ids, changes, uploads; §E.12.11.1).
    pub v2: bool,
}

/// How a [`Library`] reaches its machine.
enum Way {
    /// The site's channel to the machine (on its network).
    Channel(Arc<Channel>),
    /// Streams of the caller's ([`Library::over`]): the machine link, for a machine off
    /// site.
    Streams(stream::Streams),
}

impl Way {
    fn request(
        &self,
        host: &str,
        kind: &str,
        payload: &[u8],
        timeout: Duration,
    ) -> io::Result<Reply> {
        match self {
            Way::Channel(c) => c.request(host, kind, payload, timeout),
            Way::Streams(s) => s.request(kind, payload, timeout),
        }
    }
}

/// The site's library, as a program reaches it.
pub struct Library {
    way: Way,
    /// The library machine's fingerprint and name.
    host: String,
    name: String,
    /// The administrator's site token changes to the folders and settings carry
    /// ([`set_admin_token`](Self::set_admin_token)).
    admin_token: std::sync::Mutex<Option<String>>,
    /// How many times an upload cut part way is pushed again
    /// ([`set_upload_retries`](Self::set_upload_retries)).
    upload_retries: AtomicU32,
}

/// How many times [`Library::upload`] pushes a file again after a cut (a connection lost,
/// a stall) before it gives up, each time after the bytes the library holds
/// ([`Library::set_upload_retries`]).
pub const UPLOAD_RETRIES: u32 = 5;
/// The wait before the first push again after a cut, doubled each time up to
/// [`UPLOAD_RETRY_WAIT_MOST`].
pub const UPLOAD_RETRY_WAIT: Duration = Duration::from_secs(1);
/// The longest wait between pushes again.
pub const UPLOAD_RETRY_WAIT_MOST: Duration = Duration::from_secs(8);

/// The wait before push again number `n` (from 0).
fn retry_wait(n: u32) -> Duration {
    UPLOAD_RETRY_WAIT
        .saturating_mul(1 << n.min(16))
        .min(UPLOAD_RETRY_WAIT_MOST)
}

/// Whether an upload's push or state failed for a cut on the way (the connection lost
/// or stalled, the way down a moment): tried again. A refusal, a bad request or no room
/// is not.
fn is_cut(kind: io::ErrorKind) -> bool {
    use io::ErrorKind as K;
    matches!(
        kind,
        K::ConnectionReset
            | K::ConnectionAborted
            | K::ConnectionRefused
            | K::NotConnected
            | K::BrokenPipe
            | K::TimedOut
            | K::WouldBlock
            | K::UnexpectedEof
            | K::Interrupted
            | K::NetworkDown
            | K::NetworkUnreachable
            | K::HostUnreachable
    )
}

/// An upload's state, done: the item's id and whether it was there already.
fn upload_done(s: &Value) -> (String, bool) {
    (
        s["item"].as_str().unwrap_or("").to_owned(),
        s["existing"] == true,
    )
}

/// An upload's state, failed: why.
fn upload_failed(s: &Value) -> io::Error {
    io::Error::other(
        s["error"]
            .as_str()
            .filter(|e| !e.is_empty())
            .unwrap_or("the upload failed")
            .to_owned(),
    )
}

impl Library {
    /// Finds the site's library (the first machine to answer, within `timeout`), with
    /// this machine's site membership (`Node::enrollment`, or a device's own). A site with
    /// more than one: [`find_named`](Self::find_named), [`find_on`](Self::find_on),
    /// [`list`](Self::list).
    pub fn find(enrollment: Arc<Enrollment>, timeout: Duration) -> io::Result<Library> {
        Self::find_where(enrollment, timeout, None, |_| true)
    }

    /// The library named `name` (its own name: "MyLibrary" for a host's
    /// `LibraryServer::open(dir, "MyLibrary")`, else its machine's), within `timeout`.
    pub fn find_named(
        enrollment: Arc<Enrollment>,
        name: &str,
        timeout: Duration,
    ) -> io::Result<Library> {
        Self::find_where(enrollment, timeout, None, |i| i.name == name)
    }

    /// The library of the machine with fingerprint `fingerprint`, within `timeout`.
    pub fn find_on(
        enrollment: Arc<Enrollment>,
        fingerprint: &str,
        timeout: Duration,
    ) -> io::Result<Library> {
        Self::find_where(enrollment, timeout, Some(fingerprint), |_| true)
    }

    /// [`find_named`](Self::find_named) over the program's own channel (one endpoint
    /// toward the library's machine instead of two; the library's requests need no
    /// handler on it). On a machine whose IDN Node holds the machine's endpoint, the
    /// program's channel is `client_only`.
    pub fn find_named_via(
        channel: Arc<Channel>,
        name: &str,
        timeout: Duration,
    ) -> io::Result<Library> {
        Self::find_with(channel, Instant::now() + timeout, None, |i| i.name == name)
    }

    /// [`find_on`](Self::find_on) over the program's own channel
    /// ([`find_named_via`](Self::find_named_via)).
    pub fn find_on_via(
        channel: Arc<Channel>,
        fingerprint: &str,
        timeout: Duration,
    ) -> io::Result<Library> {
        Self::find_with(channel, Instant::now() + timeout, Some(fingerprint), |_| {
            true
        })
    }

    /// The library at the far end of the caller's own streams (the [`stream`] module): for
    /// a machine that reaches its site by the machine link alone, where the site serves
    /// its library as a link service ([`stream::SERVICE`]). `dial` opens one stream to
    /// that service for each operation. Asked whether it is a library within `timeout`.
    /// Everything works as over the channel but [`link`](Self::link), whose address is on
    /// the library's own network.
    pub fn over(dial: impl stream::Dial, timeout: Duration) -> io::Result<Library> {
        let way = Way::Streams(stream::Streams(Arc::new(dial)));
        match way.request("", kinds::HELLO, b"{}", timeout)? {
            Reply::Ok(b) => {
                let v: Value = serde_json::from_slice(&b).unwrap_or_default();
                Ok(Library {
                    way,
                    host: String::new(),
                    name: v["name"].as_str().unwrap_or("").to_owned(),
                    admin_token: std::sync::Mutex::new(None),
                    upload_retries: AtomicU32::new(UPLOAD_RETRIES),
                })
            }
            Reply::Error(e) => Err(io::Error::other(e)),
            _ => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no media library answers there",
            )),
        }
    }

    /// Every library in the site that answers within `timeout` (each machine asked once
    /// it is listed; at most 4 s for their answers once one has answered).
    pub fn list(enrollment: Arc<Enrollment>, timeout: Duration) -> io::Result<Vec<LibraryInfo>> {
        let end = Instant::now() + timeout;
        let channel = Self::channel(&enrollment, end)?;
        Self::list_via(channel, end.saturating_duration_since(Instant::now()))
    }

    /// [`list`](Self::list) over the program's own channel.
    pub fn list_via(channel: Arc<Channel>, timeout: Duration) -> io::Result<Vec<LibraryInfo>> {
        let end = Instant::now() + timeout;
        loop {
            let rx = Self::hellos(&channel, None);
            let mut out = Vec::new();
            let round = Instant::now() + Duration::from_secs(4);
            while let Ok(i) =
                rx.recv_timeout(round.min(end).saturating_duration_since(Instant::now()))
            {
                out.push(i);
            }
            if !out.is_empty() || Instant::now() >= end {
                out.sort_by(|a, b| a.name.cmp(&b.name).then(a.fingerprint.cmp(&b.fingerprint)));
                return Ok(out);
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// The membership's channel, once it has its site certificate.
    fn channel(enrollment: &Arc<Enrollment>, end: Instant) -> io::Result<Arc<Channel>> {
        // The membership's site certificate comes a moment after a program connects to
        // its Node.
        while enrollment.creds().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        Channel::start(
            ChannelConfig {
                client_only: true,
                ..ChannelConfig::new(enrollment.clone())
            },
            Arc::new(Quiet),
        )
    }

    /// The site's machines (or only `only`) asked whether they serve a library: their
    /// answers as they come.
    fn hellos(
        channel: &Arc<Channel>,
        only: Option<&str>,
    ) -> std::sync::mpsc::Receiver<LibraryInfo> {
        let (tx, rx) = std::sync::mpsc::channel();
        for d in channel
            .devices()
            .into_iter()
            .filter(|d| only.is_none_or(|f| d.fingerprint == f))
        {
            let (ch, tx) = (channel.clone(), tx.clone());
            std::thread::spawn(move || {
                let r = ch.request(&d.fingerprint, kinds::HELLO, b"{}", Duration::from_secs(3));
                if let Ok(Reply::Ok(b)) = r {
                    let v: Value = serde_json::from_slice(&b).unwrap_or_default();
                    let _ = tx.send(LibraryInfo {
                        name: v["name"]
                            .as_str()
                            .filter(|n| !n.is_empty())
                            .unwrap_or(&d.name)
                            .to_owned(),
                        machine: d.name,
                        fingerprint: d.fingerprint,
                        items: v["items"].as_u64().unwrap_or(0),
                        v2: v["v"].as_u64().unwrap_or(1) >= 2,
                    });
                }
            });
        }
        rx
    }

    fn find_where(
        enrollment: Arc<Enrollment>,
        timeout: Duration,
        only: Option<&str>,
        pick: impl Fn(&LibraryInfo) -> bool,
    ) -> io::Result<Library> {
        let end = Instant::now() + timeout;
        let channel = Self::channel(&enrollment, end)?;
        Self::find_with(channel, end, only, pick)
    }

    fn find_with(
        channel: Arc<Channel>,
        end: Instant,
        only: Option<&str>,
        pick: impl Fn(&LibraryInfo) -> bool,
    ) -> io::Result<Library> {
        loop {
            let rx = Self::hellos(&channel, only);
            let round = Instant::now() + Duration::from_secs(4);
            while let Ok(i) =
                rx.recv_timeout(round.min(end).saturating_duration_since(Instant::now()))
            {
                if pick(&i) {
                    return Ok(Library {
                        way: Way::Channel(channel),
                        host: i.fingerprint,
                        name: i.machine,
                        admin_token: std::sync::Mutex::new(None),
                        upload_retries: AtomicU32::new(UPLOAD_RETRIES),
                    });
                }
            }
            if Instant::now() >= end {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no such media library in the site",
                ));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// The library machine's fingerprint ("" for one reached with [`over`](Self::over):
    /// the caller's streams say where it is).
    pub fn host_fingerprint(&self) -> &str {
        &self.host
    }

    /// The library machine's name (the library's own name for one reached with
    /// [`over`](Self::over)).
    pub fn host_name(&self) -> &str {
        &self.name
    }

    fn ask(&self, kind: &str, payload: &[u8]) -> io::Result<Vec<u8>> {
        match self
            .way
            .request(&self.host, kind, payload, Duration::from_secs(10))?
        {
            Reply::Ok(b) => Ok(b),
            Reply::Error(e) => Err(io::Error::other(e)),
            Reply::Refused => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the library refused",
            )),
            Reply::Unknown => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "that machine has no library now",
            )),
        }
    }

    pub(crate) fn ask_json(&self, kind: &str, payload: &[u8]) -> io::Result<Value> {
        let payload = self.with_token(payload);
        serde_json::from_slice(&self.ask(kind, &payload)?).map_err(io::Error::other)
    }

    /// A JSON request carrying the site token when there is one
    /// ([`set_admin_token`](Self::set_admin_token)): the library then knows who asks (an
    /// administrator sees and changes what only administrators may, and is told of it on
    /// the changes feed). Any other payload as it is.
    fn with_token<'a>(&self, payload: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        let Some(t) = self.admin_token.lock_ok().clone() else {
            return payload.into();
        };
        match serde_json::from_slice::<Value>(payload) {
            Ok(Value::Object(mut o)) if !o.contains_key("token") => {
                o.insert("token".into(), json!(t));
                Value::Object(o).to_string().into_bytes().into()
            }
            _ => payload.into(),
        }
    }

    /// The catalog now.
    pub fn catalog(&self) -> io::Result<Catalog> {
        self.catalog_of(&[])
    }

    /// The catalog with only the items of kinds `only` (`"font"`, `"video"`…; none given:
    /// every item).
    pub fn catalog_of(&self, only: &[&str]) -> io::Result<Catalog> {
        let mut v = json!({});
        if !only.is_empty() {
            v["kinds"] = json!(only);
        }
        Catalog::from_json(&self.ask_json(kinds::CATALOG, v.to_string().as_bytes())?)
            .ok_or_else(|| io::Error::other("the library's catalog isn't readable"))
    }

    /// The item of the file at library path `path` ("Exports/Sunday/main.wav"): one in
    /// the library's folder but not yet in its index (put there a moment ago, as an
    /// export published in the library is) is looked at first.
    pub fn item_at(&self, path: &str) -> io::Result<Item> {
        Item::from_json(&self.ask_json(kinds::ITEM, json!({"path": path}).to_string().as_bytes())?)
            .ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// One item as the catalog lists it (media library v2).
    pub fn item(&self, id: &str) -> io::Result<Item> {
        Item::from_json(&self.ask_json(kinds::ITEM, json!({"id": id}).to_string().as_bytes())?)
            .ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// The library's changes after place `since` (0: all still kept), waiting up to
    /// `wait` (at most 25 s) for one: the changes, the place to ask from next, and whether
    /// some after `since` were no longer kept (read the catalog again then).
    pub fn changes(&self, since: u64, wait: Duration) -> io::Result<(Vec<Change>, u64, bool)> {
        self.changes_of(since, wait, &[])
    }

    /// [`changes`](Self::changes) with only the events of items of kinds `only` (none
    /// given: all), and every event that isn't about an item there now (a removal, a
    /// set's change).
    pub fn changes_of(
        &self,
        since: u64,
        wait: Duration,
        only: &[&str],
    ) -> io::Result<(Vec<Change>, u64, bool)> {
        let mut ask = json!({"since": since, "wait_s": wait.as_secs().min(25)});
        if !only.is_empty() {
            ask["kinds"] = json!(only);
        }
        let v = self.ask_long(kinds::CHANGES, ask, wait + Duration::from_secs(10))?;
        let events = v["events"]
            .as_array()
            .into_iter()
            .flatten()
            .map(Change::from_event)
            .collect();
        Ok((
            events,
            v["next"].as_u64().unwrap_or(since),
            v["missed"] == true,
        ))
    }

    /// Puts the file at `path` into the library's `folder` ("" at the top), resumable and
    /// checked; `progress` gets (bytes, total) as the library receives it. The item's id,
    /// and whether it was there already (the same SHA-256: that item, nothing added).
    /// Refused when it won't fit on the library's disk.
    ///
    /// A push cut part way (a connection lost, a stall) is sent again after a short wait,
    /// from the bytes the library already holds, up to
    /// [`set_upload_retries`](Self::set_upload_retries) times. The same file put into the
    /// same folder again later (within 15 minutes of the cut or stall) also goes on from
    /// there; nothing is kept through a restart of the library. A refusal is not tried
    /// again.
    pub fn upload(
        &self,
        path: &Path,
        folder: &str,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<(String, bool)> {
        let size = std::fs::metadata(path)?.len();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let v = self.ask_json(
            kinds::UPLOAD,
            json!({"name": name, "folder": folder, "size": size})
                .to_string()
                .as_bytes(),
        )?;
        self.push_offered(path, size, &v, progress)
            .map(|s| upload_done(&s))
    }

    /// The file at `path` (`size` bytes) pushed for the upload `offer` gave (`{"token",
    /// "file_id"}`: an upload, an item's new bytes, an entry's file), as
    /// [`upload`](Self::upload) pushes it: its `upload_state` once done.
    pub(crate) fn push_offered(
        &self,
        path: &Path,
        size: u64,
        offer: &Value,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<Value> {
        let (token, file_id) = (
            offer["token"].as_str().unwrap_or("").to_owned(),
            offer["file_id"].as_str().unwrap_or("").to_owned(),
        );
        let tries = self.upload_retries.load(Ordering::Relaxed);
        let mut cuts = 0;
        // After a cut: a wait, then once more (the error itself once the tries are used,
        // saying how to go on from what the library holds).
        let mut again = |e: io::Error| -> io::Result<()> {
            if cuts >= tries {
                let mins = server::UPLOAD_IDLE.as_secs() / 60;
                return Err(io::Error::new(
                    e.kind(),
                    format!(
                        "{e} (the bytes sent are kept for {mins} minutes: upload again to go on)"
                    ),
                ));
            }
            std::thread::sleep(retry_wait(cuts));
            cuts += 1;
            Ok(())
        };
        loop {
            let pushed = match &self.way {
                Way::Channel(c) => c.push(&self.host, &file_id, path, Duration::from_secs(10)),
                Way::Streams(s) => s.push(&file_id, path),
            };
            match pushed {
                Ok(Reply::Ok(_)) => {}
                Ok(Reply::Error(e)) => return Err(io::Error::other(e)),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "the library refused the file",
                    ));
                }
                Err(e) if is_cut(e.kind()) => {
                    again(e)?;
                    // (What the library made of it first: in already, or failed for good.)
                    if let Ok(s) = self.upload_state(&token) {
                        match s["state"].as_str().unwrap_or("") {
                            "done" => return Ok(s),
                            "failed" => return Err(upload_failed(&s)),
                            _ => {}
                        }
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }
            if let Some(done) = self.upload_watch(&token, size, progress, &mut again)? {
                return Ok(done);
            }
        }
    }

    /// How many times [`upload`](Self::upload) pushes a file again after a cut before it
    /// gives up ([`UPLOAD_RETRIES`]; 0: never).
    pub fn set_upload_retries(&self, tries: u32) {
        self.upload_retries.store(tries, Ordering::Relaxed);
    }

    fn upload_state(&self, token: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::UPLOAD_STATE,
            json!({"token": token}).to_string().as_bytes(),
        )
    }

    /// An upload's state followed until it is in (its state then), failed (the error) or
    /// cut (`None`, after `again`: to be pushed again).
    fn upload_watch(
        &self,
        token: &str,
        size: u64,
        progress: &mut dyn FnMut(u64, u64),
        again: &mut dyn FnMut(io::Error) -> io::Result<()>,
    ) -> io::Result<Option<Value>> {
        let mut quiet = Instant::now();
        let mut last = 0;
        loop {
            let s = match self.upload_state(token) {
                Ok(s) => s,
                // (The way to the library down a moment: asked again.)
                Err(e) if is_cut(e.kind()) => {
                    again(e)?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let done = s["done"].as_u64().unwrap_or(0);
            progress(done, size);
            match s["state"].as_str().unwrap_or("") {
                "done" => return Ok(Some(s)),
                "failed" => return Err(upload_failed(&s)),
                // Stopped part way, what arrived kept: pushed again.
                "cut" => {
                    let why = s["error"].as_str().unwrap_or("").to_owned();
                    again(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("the upload was cut: {why}"),
                    ))?;
                    return Ok(None);
                }
                _ => {}
            }
            if done != last {
                (last, quiet) = (done, Instant::now());
            } else if quiet.elapsed() > server::UPLOAD_STALLED {
                let e = io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the upload made no progress for a minute",
                );
                // Bytes still to come and none arriving: pushed again (the push stalled
                // gives way to the new one). All in and being checked: not.
                if done < size {
                    again(e)?;
                    return Ok(None);
                }
                return Err(e);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Deletes item `id` into the trash (`by`: who, for the trash and the log). Refused
    /// while held in use: [`delete_in_use`](Self::delete_in_use) overrides that.
    pub fn delete(&self, id: &str, by: &str) -> io::Result<()> {
        self.ask_json(
            kinds::DELETE,
            json!({"id": id, "by": by}).to_string().as_bytes(),
        )
        .map(|_| ())
    }

    /// Deletes item `id` although held in use, as a person confirmed: `confirm` is the
    /// item's file name (or id) typed back, `reason` for the log. The holders overridden.
    pub fn delete_in_use(
        &self,
        id: &str,
        by: &str,
        confirm: &str,
        reason: &str,
    ) -> io::Result<Vec<String>> {
        let v = self.ask_json(
            kinds::DELETE,
            json!({"id": id, "by": by, "confirm": confirm, "reason": reason})
                .to_string()
                .as_bytes(),
        )?;
        Ok(v["overridden"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect())
    }

    /// Gives item `id` a title (empty: its file's name) and tags. The item now.
    pub fn set_info(&self, id: &str, title: &str, tags: &[String]) -> io::Result<Item> {
        let v = self.ask_json(
            kinds::SET,
            json!({"id": id, "title": title, "tags": tags})
                .to_string()
                .as_bytes(),
        )?;
        Item::from_json(&v).ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// Moves item `id` into the library's `folder` ("" the top), its id kept; one held in
    /// use only with `confirm`, its file's name (or id) typed back. Its path now.
    pub fn move_item(&self, id: &str, folder: &str, confirm: Option<&str>) -> io::Result<String> {
        let v = self.ask_json(
            kinds::MOVE,
            json!({"id": id, "folder": folder, "confirm": confirm})
                .to_string()
                .as_bytes(),
        )?;
        Ok(v["path"].as_str().unwrap_or("").to_owned())
    }

    /// The trash as the library sends it: `{"trash_days", "items": [{"id", "path",
    /// "size", "sha256", "at", "by", "holders"}]}`.
    pub fn trash(&self) -> io::Result<Value> {
        self.ask_json(kinds::TRASH, b"{}")
    }

    /// Puts item `id` back from the trash (its id kept): its path now.
    pub fn restore(&self, id: &str) -> io::Result<String> {
        let v = self.ask_json(kinds::RESTORE, json!({"id": id}).to_string().as_bytes())?;
        Ok(v["path"].as_str().unwrap_or("").to_owned())
    }

    /// `holder`'s "in use" marks: `how` is `set` (replace all of them: after a restart),
    /// `add` or `remove`. A marked item can't be deleted without its name typed back. The
    /// holder's marks now.
    pub fn marks(&self, holder: &str, how: &str, ids: &[String]) -> io::Result<usize> {
        let v = self.ask_json(
            kinds::MARKS,
            json!({"holder": holder, "how": how, "ids": ids})
                .to_string()
                .as_bytes(),
        )?;
        Ok(v["count"].as_u64().unwrap_or(0) as usize)
    }

    /// The items `holder` holds in use, by id, without changing them
    /// (their count is the list's length).
    pub fn marked(&self, holder: &str) -> io::Result<Vec<String>> {
        let v = self.ask_json(
            kinds::MARKS,
            json!({"holder": holder, "how": "list"})
                .to_string()
                .as_bytes(),
        )?;
        Ok(v["ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect())
    }

    /// The library's size, its disk's free and total bytes, the trash's days, the preview
    /// copies' settings, the sync's size limit: `{"library_bytes", "free_bytes",
    /// "total_bytes", "items", "trash", "trash_days", "keep_free", "previews": {"on",
    /// "height", "kbps"}, "sync_max_mb", "sync"}`.
    pub fn space(&self) -> io::Result<Value> {
        self.ask_json(kinds::SPACE, b"{}")
    }

    /// Indexes the folder `path` on the library's machine (a NAS share mounted there; a
    /// full path) in place as `name`: its files listed as `@NAME/…`, with ids and SHA-256s,
    /// read-only to the library until [`set_share`](Self::set_share) turns writing on.
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn add_root(&self, name: &str, path: &str) -> io::Result<()> {
        self.ask_admin(kinds::ROOTS, json!({"add": name, "path": path}))
    }

    /// Stops indexing folder `name` (its files untouched).
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn remove_root(&self, name: &str) -> io::Result<()> {
        self.ask_admin(kinds::ROOTS, json!({"remove": name}))
    }

    /// Indexed folder `name`'s switches (those given): `write` (moves, deletes, merges and
    /// uploads there) and `all_files` (every file an item, not only media).
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn set_share(
        &self,
        name: &str,
        write: Option<bool>,
        all_files: Option<bool>,
    ) -> io::Result<()> {
        let mut v = json!({"share": name});
        if let Some(w) = write {
            v["write"] = json!(w);
        }
        if let Some(a) = all_files {
            v["all_files"] = json!(a);
        }
        self.ask_admin(kinds::ROOTS, v)
    }

    /// Indexed folder `name`'s index kept on the share itself (`on`), for every server
    /// indexing it, or in the library's own files.
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn set_shared_index(&self, name: &str, on: bool) -> io::Result<()> {
        self.ask_admin(kinds::ROOTS, json!({"share": name, "shared_index": on}))
    }

    /// How long deleted items stay in the trash (1–365 days).
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn set_trash_days(&self, days: u64) -> io::Result<()> {
        self.ask_admin(kinds::SETTINGS, json!({"trash_days": days}))
    }

    /// The preview copies' settings (those given): made or not (`on`, default on), their
    /// most lines (`height`, 144–1080, default 540) and picture bit rate (`kbps`,
    /// 200–8000 kbit/s, default 1500). Copies made with other settings are made again.
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn set_previews(
        &self,
        on: Option<bool>,
        height: Option<u32>,
        kbps: Option<u32>,
    ) -> io::Result<()> {
        let mut p = json!({});
        if let Some(on) = on {
            p["on"] = json!(on);
        }
        if let Some(h) = height {
            p["height"] = json!(h);
        }
        if let Some(k) = kbps {
            p["kbps"] = json!(k);
        }
        self.ask_admin(kinds::SETTINGS, json!({ "previews": p }))
    }

    /// The sync's size limit in MB (1 MB = 1 MiB; default 1024; 0: none, else up to
    /// 1 048 576): a file bigger than this isn't copied to or from other campuses on its
    /// own, only when pinned or asked for ([`fetch_here`](Self::fetch_here)) there. Copies
    /// already made stay; a higher limit copies what it now allows at the next pass.
    /// Needs an administrator's token ([`set_admin_token`](Self::set_admin_token)).
    pub fn set_sync_max_mb(&self, mb: u64) -> io::Result<()> {
        self.ask_admin(kinds::SETTINGS, json!({ "sync_max_mb": mb }))
    }

    /// The site token this library's changes to its folders and settings carry
    /// ([`add_root`](Self::add_root), [`remove_root`](Self::remove_root),
    /// [`set_trash_days`](Self::set_trash_days), [`set_previews`](Self::set_previews),
    /// [`set_sync_max_mb`](Self::set_sync_max_mb)): one for the IDN Node engine (`node`)
    /// with `control`, which the Site Manager gives a signed-in administrator (`POST
    /// /api/v1/token`). `None` takes it away. Everything else needs none.
    pub fn set_admin_token(&self, token: Option<&str>) {
        *self.admin_token.lock_ok() = token.map(str::to_owned);
    }

    /// A change only the site's administrators make: with the token, when there is one.
    fn ask_admin(&self, kind: &str, mut payload: Value) -> io::Result<()> {
        if let Some(t) = self.admin_token.lock_ok().as_deref() {
            payload["token"] = json!(t);
        }
        self.ask_json(kind, payload.to_string().as_bytes())
            .map(|_| ())
    }

    pub(crate) fn ask_long(
        &self,
        kind: &str,
        payload: Value,
        timeout: Duration,
    ) -> io::Result<Value> {
        match self.way.request(
            &self.host,
            kind,
            &self.with_token(payload.to_string().as_bytes()),
            timeout,
        )? {
            Reply::Ok(b) => serde_json::from_slice(&b).map_err(io::Error::other),
            Reply::Error(e) => Err(io::Error::other(e)),
            _ => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "that machine has no library now",
            )),
        }
    }

    /// Item `id`'s thumbnail (JPEG).
    pub fn thumbnail(&self, id: &str) -> io::Result<Vec<u8>> {
        self.ask(kinds::THUMB, id.as_bytes())
    }

    /// A link to play item `id`'s preview copy (a small MP4 for scrubbing; its state is
    /// the item's [`Item::proxy`]) straight off the library, with byte ranges as
    /// [`link`](Self::link)'s, good for [`LINK_LIFE`]. An error when it has none (yet), and
    /// from a library a program serves itself without links (that program serves its
    /// copies itself; [`server::LibraryServer::serve_links`]).
    pub fn proxy_link(&self, id: &str) -> io::Result<String> {
        let v = self.ask_json(kinds::PROXY, id.as_bytes())?;
        const NO_LINK: &str = "no link: the program serving this library serves no links (it serves its preview copies itself)";
        v["url"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other(NO_LINK))
    }

    /// Fetches item `id`'s preview copy to the file `to` as [`fetch`](Self::fetch) does an
    /// item: the way to it from any library, one a program serves itself too (which gives
    /// no [`proxy_link`](Self::proxy_link)). An error when the item has none (yet).
    pub fn proxy_fetch(
        &self,
        id: &str,
        to: &Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        self.fetch_as(&format!("{PROXY_PREFIX}{id}"), to, progress)
    }

    /// Fetches item `id` to the file `to` (its folder made), resuming what an earlier
    /// fetch left (`to.part`) and checking it whole. `progress` gets (bytes, total).
    pub fn fetch(&self, id: &str, to: &Path, progress: &mut dyn FnMut(u64, u64)) -> io::Result<()> {
        self.fetch_as(&format!("{FILE_PREFIX}{id}"), to, progress)
    }

    /// Fetches the file behind the channel file id `id` to `to`.
    fn fetch_as(&self, id: &str, to: &Path, progress: &mut dyn FnMut(u64, u64)) -> io::Result<()> {
        let mut sink = PathSink::new(to);
        match &self.way {
            Way::Channel(c) => c.fetch(&self.host, id, &mut sink, progress).map(|_| ()),
            Way::Streams(s) => s.fetch(id, &mut sink, progress),
        }
    }

    /// Fetches items `ids` into `dir` ahead of time (a playlist for today): each as its
    /// file's name; one already there with the item's size is left as it is. Each
    /// item's file, or why it couldn't be fetched. `progress` gets (item, bytes, total).
    pub fn prefetch(
        &self,
        ids: &[String],
        dir: &Path,
        progress: &mut dyn FnMut(&str, u64, u64),
    ) -> Vec<(String, io::Result<PathBuf>)> {
        let cat = self.catalog();
        ids.iter()
            .map(|id| {
                let r = (|| {
                    let cat = cat
                        .as_ref()
                        .map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
                    let item = cat
                        .item(id)
                        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such item"))?;
                    // A name from another machine's catalog: only one that stays in `dir`.
                    if !safe_name(item.name()) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "the catalog names a file outside the library",
                        ));
                    }
                    let to = dir.join(item.name());
                    if std::fs::metadata(&to).is_ok_and(|m| m.len() == item.size) {
                        return Ok(to);
                    }
                    self.fetch(id, &to, &mut |n, t| progress(id, n, t))?;
                    Ok(to)
                })();
                (id.clone(), r)
            })
            .collect()
    }

    /// A link to play item `id` straight off the library (any player opens it and seeks
    /// in it), good for [`LINK_LIFE`].
    pub fn link(&self, id: &str) -> io::Result<String> {
        let v = self.ask_json(kinds::LINK, id.as_bytes())?;
        v["url"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("no link"))
    }

    /// Recording `id`'s facts as the catalog's item has them ([`Item::recording`]), with
    /// its files: `{"id", "path", "recording", "files": [{"file", "bytes"}]}`.
    pub fn recording(&self, id: &str) -> io::Result<Value> {
        self.ask_json(kinds::RECORDING, json!({ "id": id }).to_string().as_bytes())
    }

    /// Recording `id`'s files, by their path in it, with their bytes (the desk's tracks,
    /// `session.json`, `markers.json`…).
    pub fn recording_files(&self, id: &str) -> io::Result<Vec<(String, u64)>> {
        let v = self.recording(id)?;
        Ok(v["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| Some((f["file"].as_str()?.to_owned(), f["bytes"].as_u64()?)))
            .collect())
    }

    /// A link to play file `file` of recording `id` (its path in the recording, as
    /// [`recording_files`](Self::recording_files) lists it) straight off the library,
    /// with byte ranges as [`link`](Self::link)'s, good for [`LINK_LIFE`].
    pub fn recording_link(&self, id: &str, file: &str) -> io::Result<String> {
        let v = self.ask_json(
            kinds::RECORDING_LINK,
            json!({"id": id, "file": file}).to_string().as_bytes(),
        )?;
        v["url"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("no link"))
    }

    /// Fetches file `file` of recording `id` to the file `to`, as [`fetch`](Self::fetch)
    /// does an item's (resumed, checked).
    pub fn recording_fetch(
        &self,
        id: &str,
        file: &str,
        to: &Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        self.fetch(&format!("{id}/{file}"), to, progress)
    }

    /// Puts file `file` with `bytes` into recording `id`: only a mix version's file
    /// (`mix.NAME.jsonl`, [`recording::mix_file`]) or an edit list's or its history's
    /// ([`recording::edit_file`]) of at most [`recording::PUT_MAX`] bytes; it replaces
    /// one of that name whole.
    pub fn recording_put(&self, id: &str, file: &str, bytes: &[u8]) -> io::Result<()> {
        self.recording_change(id, file, Some(bytes), None).map(drop)
    }

    /// As [`recording_put`](Self::recording_put) (`bytes`) or
    /// [`recording_take_out`](Self::recording_take_out) (none), only when the recording
    /// has the copy `was` of the file now (its bytes and time as
    /// [`recording`](Self::recording) lists them; `None`: no such file): refused with
    /// [`recording::CHANGED_SINCE`] otherwise. The copy it has from now.
    pub fn recording_change_from(
        &self,
        id: &str,
        file: &str,
        bytes: Option<&[u8]>,
        was: Option<(u64, u64)>,
    ) -> io::Result<Option<(u64, u64)>> {
        self.recording_change(id, file, bytes, Some(was))
    }

    /// Says which edit lists of recording `id` this machine has open now (`open`; said
    /// again within [`recording::HOLD_FOR`] while it has), and answers every list held:
    /// its name, the machine it is open on, and whether that is this one
    /// ([`kinds::RECORDING_HOLD`]).
    pub fn recording_hold(
        &self,
        id: &str,
        open: &[String],
    ) -> io::Result<Vec<(String, String, bool)>> {
        let v = self.ask_json(
            kinds::RECORDING_HOLD,
            json!({"id": id, "open": open}).to_string().as_bytes(),
        )?;
        Ok(v["held"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| {
                Some((
                    h["name"].as_str()?.to_owned(),
                    h["by"].as_str().unwrap_or("").to_owned(),
                    h["mine"] == true,
                ))
            })
            .collect())
    }

    /// Takes the mix version or edit list file `file` out of recording `id` at the
    /// library (one stored in the library that its operator now keeps on a machine only,
    /// or deleted).
    pub fn recording_take_out(&self, id: &str, file: &str) -> io::Result<()> {
        self.recording_change(id, file, None, None).map(drop)
    }

    fn recording_change(
        &self,
        id: &str,
        file: &str,
        bytes: Option<&[u8]>,
        was: Option<Option<(u64, u64)>>,
    ) -> io::Result<Option<(u64, u64)>> {
        let remove = bytes.is_none();
        let bytes = bytes.unwrap_or_default();
        // (Said here too: a file that can't be taken isn't sent.)
        recording::put_ok(file, bytes.len() as u64)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let mut ask = json!({"id": id, "file": file});
        if remove {
            ask["remove"] = json!(true);
        }
        if let Some(was) = was {
            ask["was"] = was.map_or(Value::Null, |(b, ms)| json!({"bytes": b, "mtime_ms": ms}));
        }
        let head = self.with_token(ask.to_string().as_bytes()).into_owned();
        let mut payload = Vec::with_capacity(head.len() + 1 + bytes.len());
        payload.extend_from_slice(&head);
        payload.push(b'\n');
        payload.extend_from_slice(bytes);
        match self
            .way
            .request(&self.host, kinds::RECORDING_PUT, &payload, PUT_WAIT)?
        {
            Reply::Ok(b) => Ok(serde_json::from_slice::<Value>(&b)
                .ok()
                .and_then(|v| v["bytes"].as_u64().zip(v["mtime_ms"].as_u64()))),
            Reply::Error(e) => Err(io::Error::other(e)),
            Reply::Refused => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the library refused",
            )),
            Reply::Unknown => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "that machine has no library now",
            )),
        }
    }

    /// Asks the library's machine to download `url` (a preset, `1080p`, or a format id:
    /// IDN Data's choices, idn-data.md §D.6) into `folder` of the library: its job.
    pub fn download(&self, url: &str, choice: &str, title: &str, folder: &str) -> io::Result<u64> {
        let v = self.ask_json(
            kinds::DOWNLOAD,
            json!({"url": url, "choice": choice, "title": title, "folder": folder})
                .to_string()
                .as_bytes(),
        )?;
        v["job"].as_u64().ok_or_else(|| io::Error::other("no job"))
    }

    /// How download `job` is doing.
    pub fn job(&self, job: u64) -> io::Result<Job> {
        let v = self.ask_json(kinds::JOB, job.to_string().as_bytes())?;
        Ok(job_from_json(&v))
    }
}

/// A job's state as JSON (the library's machine) and back (a program).
pub fn job_from_json(v: &Value) -> Job {
    Job {
        state: v["state"].as_str().unwrap_or("queued").to_owned(),
        done: v["done"].as_u64().unwrap_or(0),
        total: v["total"].as_u64(),
        item: v["item"].as_str().map(str::to_owned),
        error: v["error"].as_str().map(str::to_owned),
    }
}

/// The library's facts ([`META_FILE`]) as IDN Data writes them: by item id (the lasting
/// one), the file's size and time they were found for, and duration, size in pixels,
/// codec, alpha, sound tracks, thumbnail, preview copy.
pub fn read_meta(dir: &Path) -> BTreeMap<String, Value> {
    load_meta(dir)["items"]
        .as_object()
        .map(|o| o.clone().into_iter().collect())
        .unwrap_or_default()
}

/// [`META_FILE`] as it is, `Null` when there is none. One that can't be read is set aside
/// and said (IDN Data writes it again), not read as empty and then saved over.
fn load_meta(dir: &Path) -> Value {
    idn_common::fsutil::load_json(&dir.join(META_DIR).join(META_FILE))
        .unwrap_or_else(|e| {
            idn_open_protocol::log::log(&format!("library: {e}"));
            None
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An upload is pushed again after a cut on the way, never after a refusal; the waits
    /// between grow and stay short.
    #[test]
    fn only_a_cut_upload_is_pushed_again() {
        use io::ErrorKind as K;
        for k in [
            K::ConnectionReset,
            K::ConnectionAborted,
            K::TimedOut,
            K::UnexpectedEof,
        ] {
            assert!(is_cut(k), "{k:?}");
        }
        for k in [
            K::PermissionDenied,
            K::InvalidInput,
            K::NotFound,
            K::StorageFull,
            K::Other,
        ] {
            assert!(!is_cut(k), "{k:?}");
        }
        let waits: Vec<u64> = (0..6).map(|n| retry_wait(n).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 8, 8]);
        assert_eq!(retry_wait(u32::MAX), UPLOAD_RETRY_WAIT_MOST);
    }

    #[test]
    fn file_names_made_safe() {
        assert_eq!(
            safe_file_name("../x/Easter.mp4").as_deref(),
            Some("Easter.mp4")
        );
        assert_eq!(safe_file_name("C:\\a\\b?.mp4").as_deref(), Some("b_.mp4"));
        assert_eq!(safe_file_name("take. ").as_deref(), Some("take"));
        assert_eq!(safe_file_name("con.mp4").as_deref(), Some("_con.mp4"));
        assert_eq!(safe_file_name("NUL").as_deref(), Some("_NUL"));
        for gone in ["", ".hidden", "x.mp4.part", "...", "a/"] {
            assert_eq!(safe_file_name(gone), None, "{gone}");
        }
        // At most 200 bytes, cut between characters.
        let s = safe_file_name(&"é".repeat(150)).unwrap();
        assert_eq!(s, "é".repeat(100));
        assert_eq!(safe_file_name(&"a".repeat(300)).unwrap().len(), 200);
    }

    /// The catalog from the index: lasting ids, titles and tags from the index, IDN
    /// Data's facts by id (only for this very file); hidden files and partial downloads
    /// left out; the same read beside the keeper ([`server::read_catalog`]).
    #[test]
    fn a_folder_becomes_a_catalog() {
        let dir = idn_common::testing::TempDir::new("library");
        std::fs::create_dir_all(dir.join("Sunday")).unwrap();
        std::fs::create_dir_all(dir.join("Empty")).unwrap();
        std::fs::write(dir.join("Sunday/Welcome.mp4"), b"video").unwrap();
        std::fs::write(dir.join("Sunday/Welcome.mp4.part"), b"half").unwrap();
        std::fs::write(dir.join("Background.png"), b"png").unwrap();
        std::fs::write(dir.join("notes.txt"), b"not media").unwrap();
        std::fs::write(dir.join(".hidden.mp4"), b"x").unwrap();
        let s = server::LibraryServer::open(&dir, "SERVER").unwrap();
        let c = s.catalog();
        assert_eq!(c.folders, ["Empty", "Sunday"]);
        let mut paths: Vec<&str> = c.items.iter().map(|i| i.path.as_str()).collect();
        paths.sort();
        // (Every file in the library's own folder is an item, of its kind.)
        assert_eq!(paths, ["Background.png", "Sunday/Welcome.mp4", "notes.txt"]);
        assert_eq!(
            c.items
                .iter()
                .find(|i| i.path == "notes.txt")
                .map(|i| i.kind.as_str()),
            Some("document")
        );
        let w = c
            .items
            .iter()
            .find(|i| i.path == "Sunday/Welcome.mp4")
            .unwrap()
            .clone();
        assert_eq!(w.id.len(), 16);
        assert_eq!(
            (w.kind.as_str(), w.folder.as_str(), w.title.as_str(), w.size),
            ("video", "Sunday", "Welcome", 5)
        );
        let b = c
            .items
            .iter()
            .find(|i| i.path == "Background.png")
            .unwrap()
            .id
            .clone();
        // IDN Data's facts for this very file are taken, by id; stale ones aren't.
        let meta = json!({"items": {
            (w.id.clone()): {"size": 5, "modified": w.modified, "duration": 12.5,
                           "width": 1920, "height": 1080, "codec": "h264", "thumb": true,
                           "proxy": {"state": "ready", "size": 3, "height": 540,
                                     "made_for": [540, 1500]}},
            (b.clone()): {"size": 999, "modified": 1, "duration": 3.0}
        }});
        std::fs::write(dir.join(".library/library.json"), meta.to_string()).unwrap();
        let it = s.set_info(&w.id, "Welcome!", &["intro".into()]).unwrap();
        assert_eq!(
            (
                it.title.as_str(),
                it.duration,
                it.width,
                it.thumb,
                it.tags.clone()
            ),
            (
                "Welcome!",
                Some(12.5),
                Some(1920),
                true,
                vec!["intro".to_string()]
            )
        );
        assert_eq!(s.item(&b).unwrap().duration, None);
        // Its preview copy as the catalog tells it (the facts' own fields left out).
        assert_eq!(
            it.proxy.as_ref().map(Proxy::to_json),
            Some(json!({"state": "ready", "size": 3, "height": 540}))
        );
        assert_eq!(s.item(&b).unwrap().proxy, None);
        // Moved: the id, title, tags and facts stay with it.
        let e = s.move_item(&w.id, "Archive", None).unwrap();
        assert_eq!(e.path, "Archive/Welcome.mp4");
        let c = s.catalog();
        let moved = c.item(&w.id).unwrap();
        assert_eq!(
            (moved.title.as_str(), moved.duration, moved.proxy.is_some()),
            ("Welcome!", Some(12.5), true)
        );
        assert_eq!(Catalog::from_json(&c.to_json()).unwrap(), c);
        let text: Value = serde_json::from_slice(&c.to_json_text()).unwrap();
        assert_eq!(text, c.to_json());
        // A program beside the keeper reads the same catalog from the index's file.
        // (Their SHA-256s may not be written yet: compared without.)
        let beside = server::read_catalog(&dir, "SERVER").unwrap();
        let named = |c: &Catalog| -> Vec<(String, String, String)> {
            c.items
                .iter()
                .map(|i| (i.id.clone(), i.path.clone(), i.title.clone()))
                .collect()
        };
        assert_eq!(named(&beside), named(&c));
        assert!(beside.folders.contains(&"Archive".to_owned()));
        // A catalog's item without a path isn't one.
        assert!(Item::from_json(&json!({"id": "0123456789abcdef"})).is_none());
    }

    /// A library served over loopback streams, each one a connection, as machine
    /// "Remote".
    fn served(lib: &Arc<server::LibraryServer>) -> impl stream::Dial {
        use std::net::{TcpListener, TcpStream};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let lib = Arc::downgrade(lib);
        std::thread::spawn(move || {
            for s in l.incoming() {
                let (Ok(mut s), Some(lib)) = (s, lib.upgrade()) else {
                    return;
                };
                std::thread::spawn(move || {
                    let from = idn_open_protocol::channel::Peer {
                        fingerprint: "ab".repeat(32),
                        name: "Remote".into(),
                        kind: "app".into(),
                    };
                    let _ = lib.serve_stream(&from, &mut s);
                });
            }
        });
        move |_bulk: bool| -> io::Result<Box<dyn stream::LibraryStream>> {
            Ok(Box::new(TcpStream::connect(addr)?))
        }
    }

    /// The client's kind filter on the catalog and the changes; a kind said against an
    /// older revision (refused), overwritten (what it replaced kept) and given back from
    /// that version; an attachment with the same revision style; a fetch kept as the
    /// item's last use.
    #[test]
    fn the_client_filters_by_kind_and_undoes_an_overwrite() {
        let base = idn_common::testing::TempDir::new("lib-client-kinds");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Welcome.mp4"), b"video bytes").unwrap();
        std::fs::write(dir.join("Notes.pdf"), b"%PDF notes").unwrap();
        let server = server::LibraryServer::open(&dir, "MyLibrary").unwrap();
        // (Hashed first: the background's hashing raises revisions.)
        let end = Instant::now() + Duration::from_secs(10);
        while !server.index.lock_ok().unhashed().is_empty() {
            assert!(Instant::now() < end, "never hashed");
            std::thread::sleep(Duration::from_millis(50));
        }
        let lib = Library::over(served(&server), Duration::from_secs(5)).unwrap();
        let (video, pdf) = (
            server.id_of("Welcome.mp4").unwrap(),
            server.id_of("Notes.pdf").unwrap(),
        );
        // Only the kinds asked for; none asked: all.
        let ids = |c: Catalog| -> Vec<String> {
            let mut v: Vec<String> = c.items.into_iter().map(|i| i.id).collect();
            v.sort();
            v
        };
        assert_eq!(
            ids(lib.catalog_of(&["document"]).unwrap()),
            std::slice::from_ref(&pdf)
        );
        assert_eq!(
            ids(lib.catalog_of(&["document", "video"]).unwrap()).len(),
            2
        );
        assert!(lib.catalog_of(&["font"]).unwrap().items.is_empty());
        assert_eq!(ids(lib.catalog().unwrap()).len(), 2);
        let (_, since, _) = lib.changes(0, Duration::ZERO).unwrap();
        lib.set_info(&video, "Welcome", &[]).unwrap();
        lib.set_info(&pdf, "Notes", &[]).unwrap();
        let about = |ch: &[Change]| -> Vec<String> { ch.iter().map(|c| c.id.clone()).collect() };
        let (ch, _, _) = lib
            .changes_of(since, Duration::ZERO, &["document"])
            .unwrap();
        assert_eq!(about(&ch), std::slice::from_ref(&pdf));
        let (ch, _, _) = lib.changes(since, Duration::ZERO).unwrap();
        assert_eq!(about(&ch), [video.clone(), pdf.clone()]);

        // A kind said against an older revision: refused; overwriting it: done, the kind
        // it replaced kept, and given back from there.
        let rev = lib.item(&pdf).unwrap().rev;
        let e = lib
            .set_kind(&pdf, "package", Rev::seen(rev - 1))
            .unwrap_err();
        assert!(e.to_string().starts_with(index::CHANGED_ELSEWHERE), "{e}");
        let over = Rev {
            rev: Some(rev - 1),
            overwrite: true,
        };
        assert_eq!(lib.set_kind(&pdf, "package", over).unwrap().kind, "package");
        let v = lib.replaced(Some(pdf.as_str())).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(
            (v[0].what.as_str(), v[0].of.as_str(), v[0].by.as_str()),
            ("item", pdf.as_str(), "Remote")
        );
        assert_eq!(v[0].was["kind"], "document");
        let back = Item::from_json(&lib.replaced_restore(&v[0].id).unwrap()).unwrap();
        assert_eq!(
            (back.id.as_str(), back.kind.as_str()),
            (pdf.as_str(), "document")
        );
        let v = lib.replaced(None).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].was["kind"], "package");
        // Attached and detached with the revision seen, the same style.
        let it = lib
            .attach(&pdf, &video, "notes", Rev::seen(back.rev))
            .unwrap();
        assert_eq!(it.attached_to.as_deref(), Some(video.as_str()));
        assert!(lib.detach(&pdf, Rev::seen(back.rev)).is_err());
        assert!(
            lib.detach(&pdf, Rev::default())
                .unwrap()
                .attached_to
                .is_none()
        );

        // A fetch: the item's last use.
        assert_eq!(lib.item(&video).unwrap().used, 0);
        lib.fetch(&video, &base.join("copy.mp4"), &mut |_, _| {})
            .unwrap();
        assert!(lib.item(&video).unwrap().used > 0);
        drop(lib);
        drop(server);
    }

    /// A recording read from another machine: its facts, its files, one file fetched by
    /// its path in it, never one outside it.
    #[test]
    fn a_recording_read_from_another_machine() {
        let base = idn_common::testing::TempDir::new("lib-client-recording");
        let dir = base.join("library");
        let rec = recording::fake(&dir, "Sunday", 4800);
        std::fs::write(dir.join("Notes.pdf"), b"%PDF notes").unwrap();
        let server = server::LibraryServer::open(&dir, "MyLibrary").unwrap();
        let lib = Library::over(served(&server), Duration::from_secs(5)).unwrap();
        let c = lib.catalog_of(&[recording::KIND]).unwrap();
        assert_eq!(c.items.len(), 1);
        let (id, facts) = (c.items[0].id.clone(), c.items[0].recording.clone().unwrap());
        assert_eq!(
            (facts["rate"].as_u64(), facts["format"].as_str()),
            (Some(48_000), Some("float32"))
        );
        assert_eq!(lib.item(&id).unwrap().recording, Some(facts));
        assert_eq!(
            lib.recording(&id).unwrap()["recording"]["tracks"][1]["name"],
            "Keys"
        );
        let vox = std::fs::read(rec.join("01 Vox.wav")).unwrap();
        let files = lib.recording_files(&id).unwrap();
        assert!(files.contains(&("01 Vox.wav".to_owned(), vox.len() as u64)));
        assert!(files.iter().any(|(f, _)| f == recording::SESSION));
        let to = base.join("copy/01 Vox.wav");
        lib.recording_fetch(&id, "01 Vox.wav", &to, &mut |_, _| {})
            .unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), vox);
        for bad in ["../Notes.pdf", "/etc/passwd", "nothing.wav"] {
            let to = base.join("bad");
            assert!(
                lib.recording_fetch(&id, bad, &to, &mut |_, _| {}).is_err(),
                "{bad}"
            );
        }
        let pdf = server.id_of("Notes.pdf").unwrap();
        assert!(lib.recording(&pdf).is_err());
        assert!(
            lib.recording_fetch(&pdf, "x", &base.join("bad"), &mut |_, _| {})
                .is_err()
        );
        // Each file's time is said, for a reader following it.
        let v = lib.recording(&id).unwrap();
        assert!(
            v["files"]
                .as_array()
                .unwrap()
                .iter()
                .all(|f| f["mtime_ms"].as_u64().is_some_and(|t| t > 0)),
            "{v}"
        );
        // A mix version put back into it; nothing else, and only into a recording.
        let mix =
            b"{\"at\": 0, \"rate\": 48000, \"base\": \"moves.jsonl\", \"version\": \"follow\"}\n";
        lib.recording_put(&id, "mix.follow.jsonl", mix).unwrap();
        assert_eq!(std::fs::read(rec.join("mix.follow.jsonl")).unwrap(), mix);
        assert!(
            lib.recording_files(&id)
                .unwrap()
                .contains(&("mix.follow.jsonl".to_owned(), mix.len() as u64))
        );
        for bad in [
            "session.json",
            "../mix.a.jsonl",
            "mix.a/b.jsonl",
            "01 Vox.wav",
        ] {
            assert!(lib.recording_put(&id, bad, b"x").is_err(), "{bad}");
        }
        assert_ne!(std::fs::read(rec.join("01 Vox.wav")).unwrap(), b"x");
        assert!(lib.recording_put(&pdf, "mix.a.jsonl", b"x").is_err());
        // The library's own check, without the client's: a request that says a bad name,
        // no line end, or too many bytes is refused.
        let peer = idn_open_protocol::channel::Peer {
            fingerprint: "AB".into(),
            name: "BOOTH".into(),
            kind: "app".into(),
        };
        let put = |head: Value, body: &[u8]| {
            let mut p = head.to_string().into_bytes();
            p.push(b'\n');
            p.extend_from_slice(body);
            server.recording_put(&peer, &p)
        };
        assert!(put(json!({"id": &id, "file": "mix.b.jsonl"}), b"ok").is_ok());
        assert!(put(json!({"id": &id, "file": "markers.json"}), b"{}").is_err());
        let big = vec![b' '; recording::PUT_MAX as usize + 1];
        assert!(put(json!({"id": &id, "file": "mix.b.jsonl"}), &big).is_err());
        assert_eq!(std::fs::read(rec.join("mix.b.jsonl")).unwrap(), b"ok");
        assert!(server.recording_put(&peer, b"{\"id\": 1}").is_err());
        // An edit list open on one machine is that machine's alone: a second one is
        // told who has it, and nothing of the list is taken from it meanwhile.
        let stage = idn_open_protocol::channel::Peer {
            fingerprint: "CD".into(),
            name: "STAGE".into(),
            kind: "app".into(),
        };
        let put_from = |who: &idn_open_protocol::channel::Peer, head: Value, body: &[u8]| {
            let mut p = head.to_string().into_bytes();
            p.push(b'\n');
            p.extend_from_slice(body);
            server.recording_put(who, &p)
        };
        let cut = json!({"id": &id, "file": "edit.cut.json"});
        let v = put_from(&peer, cut.clone(), b"one").unwrap();
        let first = json!({"bytes": 3, "mtime_ms": v["mtime_ms"]});
        let hold = |who: &idn_open_protocol::channel::Peer, open: Value| {
            server
                .recording_hold(who, &json!({"id": &id, "open": open}))
                .unwrap()
        };
        let v = hold(&peer, json!(["cut"]));
        assert_eq!(
            v["held"],
            json!([{"name": "cut", "by": "BOOTH", "mine": true}])
        );
        let v = hold(&stage, json!(["cut"]));
        assert_eq!(
            v["held"],
            json!([{"name": "cut", "by": "BOOTH", "mine": false}])
        );
        assert_eq!(recording::held_by(&rec, "cut").as_deref(), Some("BOOTH"));
        let e = put_from(&stage, cut.clone(), b"stage's").unwrap_err();
        assert!(e.contains("is open on BOOTH"), "{e}");
        let mut out = cut.clone();
        out["remove"] = json!(true);
        assert!(put_from(&stage, out, b"").is_err());
        assert!(put_from(&peer, cut.clone(), b"two!").is_ok());
        // The mark is the library's own: never listed, read or put.
        assert!(
            !lib.recording_files(&id)
                .unwrap()
                .iter()
                .any(|(f, _)| f.ends_with(".held"))
        );
        assert!(put_from(&peer, json!({"id": &id, "file": "edit.cut.held"}), b"{}").is_err());
        // A desk's question to its Node is its machine's own too.
        recording::ask(&rec, "cut").unwrap();
        recording::ask(&rec, "a-b_2").unwrap();
        assert_eq!(recording::asked(&rec), ["a-b_2", "cut"]);
        assert!(recording::ask_waiting(&rec, "cut"));
        assert!(
            !lib.recording_files(&id)
                .unwrap()
                .iter()
                .any(|(f, _)| f.ends_with(".ask"))
        );
        assert!(recording::file_in(&rec, "edit.cut.ask").is_none());
        assert!(put_from(&peer, json!({"id": &id, "file": "edit.cut.ask"}), b"").is_err());
        recording::ask_done(&rec, "cut");
        recording::ask_done(&rec, "a-b_2");
        assert!(recording::asked(&rec).is_empty() && !recording::ask_waiting(&rec, "cut"));
        // Let go (named no more): free again, the mark gone.
        let v = hold(&peer, json!([]));
        assert_eq!(v["held"], json!([]));
        assert_eq!(recording::held_by(&rec, "cut"), None);
        // A copy made from another one than the library has now is not written over it.
        let mut stale = cut.clone();
        stale["was"] = first;
        let e = put_from(&stage, stale.clone(), b"from the first").unwrap_err();
        assert!(e.contains(recording::CHANGED_SINCE), "{e}");
        stale["remove"] = json!(true);
        assert!(put_from(&stage, stale, b"").is_err());
        assert_eq!(std::fs::read(rec.join("edit.cut.json")).unwrap(), b"two!");
        let (b, ms) = recording::stamp(&rec, "edit.cut.json").unwrap();
        let mut fresh = cut.clone();
        fresh["was"] = json!({"bytes": b, "mtime_ms": ms});
        assert!(put_from(&stage, fresh, b"from the second").is_ok());
        let mut new = json!({"id": &id, "file": "edit.new.json", "was": null});
        assert!(put_from(&stage, new.clone(), b"made here").is_ok());
        assert!(put_from(&stage, new.clone(), b"made twice").is_err());
        new["file"] = json!("edit.cut.json");
        assert!(put_from(&stage, new, b"over one there").is_err());
        // A list a desk on the library's own machine has open (its lock held) is that
        // desk's; a lock a stopped desk left behind holds nothing.
        let lock = std::fs::File::create(rec.join("edit.cut.lock")).unwrap();
        assert!(recording::locked(&rec).is_empty());
        assert!(put_from(&stage, cut.clone(), b"free").is_ok());
        lock.try_lock().unwrap();
        assert_eq!(recording::locked(&rec), ["cut"]);
        assert!(put_from(&stage, cut.clone(), b"held here").is_err());
        let v = hold(&stage, json!(["cut"]));
        assert_eq!(v["held"][0]["mine"], false, "{v}");
        drop(lock);
        assert!(put_from(&stage, cut, b"free again").is_ok());
        drop(lib);
        drop(server);
    }
}
