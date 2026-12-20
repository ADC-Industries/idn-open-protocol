//! The channel's request types (§E.12.11).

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
