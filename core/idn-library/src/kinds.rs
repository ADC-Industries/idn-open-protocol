//! The channel's request types (§E.12.11).

/// `{}` → `{"name", "items", "version", "away"?, "unsaved"?}`: is this the library (`away`,
/// `unsaved`: as [`SPACE`]).
pub const HELLO: &str = "idn.library.hello";
/// `{"kinds"?, "archived"?, "coming"?, "protected"?, "pinned"?}` → the [`Catalog`](super::Catalog)
/// as JSON (only items of those kinds when given; only those archived or not, being
/// restored or not, protected or not, pinned or not when given).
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
/// needs `as`: `"new"` (a new id) or `"unmerge"` (its old id, sets and marks back). (The
/// same word as `"how"`: for a program on the library's machine, whose `"as"` says who asks.)
pub const RESTORE: &str = "idn.library.restore";
/// `{"holder", "how": "set"|"add"|"remove", "ids"}` → `{"count", "unknown": [ids]}`: the
/// holder's marks now, and the ids of `ids` no item has (nothing marked for them).
/// `"how": "list"` → `{"count", "ids"}`.
pub const MARKS: &str = "idn.library.marks";
/// `{}` → `{"library_bytes", "free_bytes", "total_bytes", "items", "trash",
/// "trash_days", "keep_free", "previews", "backup_switcher_recordings"}`, and `"thumbnails": {"made_here": true,
/// "error"?}` from a library a program serves itself that makes its thumbnails. `"away"`: why
/// its folder is out of reach, `"unsaved"`: why its index can't be written, while so (nothing
/// is changed then).
pub const SPACE: &str = "idn.library.space";
/// `{"trash_days"?, "previews"?: {"on"?, "height"?, "kbps"?},
/// "backup_switcher_recordings"?}` → the space and settings.
pub const SETTINGS: &str = "idn.library.settings";
/// `{"add": NAME, "path"}` / `{"remove": NAME}` / `{"share": NAME, "write"?,
/// "all_files"?}` / `{}` → `{"roots": {NAME: path}, "shares": {NAME: {"path", "write",
/// "all_files", "shared_index", "away"?}}}` (`away`: why it is out of reach now): folders indexed in place (a NAS share; items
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
/// "folder"?}` → the set (`folder`: where `add` puts new ones; else the set's top).
pub const SET_ITEMS: &str = "idn.library.set_items";
/// `{"id", "holder"?, "with_children"?}` → `{"deleted": [ids]}`. Kept for the trash's days
/// ([`REPLACED`]), as deleted entries and folders are.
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
/// `was` with its `"set"`), kept for the trash's days. An item's old bytes are listed too:
/// `"file": true` those a replace kept here, `"in_store": true` those only the library's
/// bucket has, its file having changed since they were sent. And what was deleted of sets,
/// `"deleted": true`: `what` `set`, `entries` or `folder` (`of` their set). A set's,
/// or its entry's, only to those who may see the set.
pub const REPLACED: &str = "idn.library.replaced";
/// `{"id", "rev"?, "holder"?}` → the item or set as it is now, given back what version
/// `id` had (an item its title, tags, kind and programs' data; a set its name, items,
/// entries, folders, layout, rights and holder). What it replaces is kept as a version
/// in turn. What was deleted comes back where it was. Bytes only the bucket has are
/// fetched after the answer (`restored` then).
pub const REPLACED_RESTORE: &str = "idn.library.replaced_restore";
// Recordings (a desk's multitrack, one item a folder; [`crate::recording`]).
/// `{"id"}` → `{"id", "path", "recording", "files": [{"file", "bytes"}], "archived"}`:
/// a recording's facts (as the catalog's item has them) and its files. An archived
/// recording's facts are those it had when archived, and its files in the bucket are
/// listed too, each `"archived": true` (fetching one brings the recording back).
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
/// `{"id", "mode"?, "per_s"?}` → a recording described for a browser's player
/// ([`crate::play`]): its length, the segment grid, its tracks and mix, its markers, and
/// the links (by a token, as [`LINK`]'s) its segments and waveforms are fetched from over
/// HTTP. Refused while it is still being recorded or fetched.
pub const RECORDING_PLAY: &str = "idn.library.recording_play";
/// `{"id", "track": N | "mix", "per_s"?}` → `{"per_s", "pairs"}`: a track's waveform
/// (or the mix's outline) at `per_s` pairs a second, `pairs` base64 of signed bytes
/// (low, high; full scale ±127), as a browser's player takes it ([`crate::play`]).
pub const RECORDING_PEAKS: &str = "idn.library.recording_peaks";
/// `{"how"?: "status" | "start" | "stop"}` → `{"state", "files", "hashed", "bytes",
/// "hashed_bytes", "skipped", "put_right", "new_ids", "edited", "kept_aside", "started",
/// "ended"}`: every file read again in the background and compared with its item's SHA-256,
/// and the items that carry another file's, or whose file was edited, put right at the end
/// ([`crate::server::LibraryServer::check_start`]).
pub const CHECK: &str = "idn.library.check";
// The archive tier, pins, protection and the listened-to log ([`crate::archive`]).
/// `{"id"}` or `{"folder"}` → `{"queued": [ids], "skipped": [{"id", "why", "code"}]}`: items'
/// bytes moved into the library's bucket, a recording's sound files (`archived` and
/// `archive_progress` events; an `archive_failed` event when one can't be). One in both places
/// is only checked, not sent again.
pub const ARCHIVE: &str = "idn.library.archive";
/// `{"id"}` or `{"folder"}` → as [`ARCHIVE`]: a copy of items' bytes sent to the library's
/// bucket, their files kept (`archive_progress`, then `copied`).
pub const ARCHIVE_COPY: &str = "idn.library.archive_copy";
/// `{"id"}` or `{"folder"}` → `{"forgotten": [ids], "skipped": [{"id", "why", "code"}]}`: the
/// copies in the bucket of items in both places deleted, their files kept (`copy_forgotten`).
/// Each file is read first: a copy stays while its file isn't here with the bytes that were sent.
pub const ARCHIVE_FORGET_COPY: &str = "idn.library.archive_forget_copy";
/// `{"id"}` or `{"folder"}`, `"keep"?` → as [`ARCHIVE`]: archived items brought back into the
/// library's folder (`restore_progress`, then `restored`), their copies in the bucket kept or
/// not (`keep`; left out: as the archive's `keep_copy_on_restore`).
pub const ARCHIVE_RESTORE: &str = "idn.library.archive_restore";
/// `{"ids": [ids]}` → `{"order": [ids]}`: the archived items to be brought back in this order,
/// the others after them; the one under way makes way for one ahead of it and goes on from
/// what it has. One that doesn't wait is passed over.
pub const ARCHIVE_ORDER: &str = "idn.library.archive_order";
/// `{"id"}` or `{"folder"}` → `{"stopped": [ids], "dropped": [ids]}`: the items' jobs under way
/// stopped (an `archive_failed` event with the code `cancelled`), those waiting taken out. The
/// items stay where they are.
pub const ARCHIVE_CANCEL: &str = "idn.library.archive_cancel";
/// `{"on"}` → `{"uploads_held"}`: nothing is sent to the bucket from now on (`true`), also after
/// the library is opened anew, until it is asked for again (`false`).
pub const ARCHIVE_HOLD_UPLOADS: &str = "idn.library.archive_hold_uploads";
/// `{}` → `{"taken": N}`: the objects of the items taken from a copy of a library are this
/// library's own from now on, to delete once it needs them no more. An administrator's call,
/// only for when the library that copy was made of is gone for good: one that is still there
/// loses the bytes of its items as this one deletes its own. There is no undo.
pub const ARCHIVE_TAKE_OVER: &str = "idn.library.archive_take_over";
/// `{}` → `{"stopped": [ids], "dropped": [ids]}`: the archive's jobs under way stopped, those
/// waiting dropped, as [`ARCHIVE_CANCEL`] for every item.
pub const ARCHIVE_STOP: &str = "idn.library.archive_stop";
/// `{}` → `{"location", "folder", "location_state", "archived_items", "archived_bytes",
/// "totals", "queued", "running": {"id", "what", "done", "total"}, "up": {"queued", "running"},
/// "down": {"queued", "running"}, "uploads_held", "waiting_s", "last_error",
/// "delete_failed", "delete_waiting", "problems"}` (also [`SPACE`]'s `"archive"`).
pub const ARCHIVE_STATUS: &str = "idn.library.archive_status";
/// `{"id", "why"?}` → `{"hold", "path"}`: the item's file held in its place while a program uses
/// it from `path`; said with the item (`held_by`). Refused with the code `cloud`, `busy` or
/// `no_such_item`. It ends with [`RELEASE`], or once whoever asked is gone
/// ([`crate::archive::HOLD_KEPT`] for a machine of the site).
pub const HOLD: &str = "idn.library.hold";
/// `{"hold"}` → `{"released"}`: a hold of one's own (an administrator: any) let go of.
pub const RELEASE: &str = "idn.library.release";
/// `{"id"}` → the item: never archived, by the library's rule or asked.
pub const PIN: &str = "idn.library.pin";
/// `{"id"}` → the item: no longer pinned.
pub const UNPIN: &str = "idn.library.unpin";
/// `{"id"}` → the item: protected (`"protected": {"by", "at"}`): not deleted, replaced,
/// merged away or removed by a rule until unprotected.
pub const PROTECT: &str = "idn.library.protect";
/// `{"id"}` → the item: no longer protected (an administrator, or who protected it).
pub const UNPROTECT: &str = "idn.library.unprotect";
/// `{"id"?, "user"?, "from"?, "to"?, "after"?, "limit"?}` → `{"on", "entries": [{"seq",
/// "at", "id", "user", "machine", "how"}], "next"}`: the listened-to log, a page at a time
/// ([`idn_common::listened`], IDN Voice's too; administrators only).
pub const LISTENED: &str = "idn.library.listened";
// Transcripts, made on request only ([`crate::transcripts`]).
/// `{"id", "track"?, "language"?, "model"?, "again"?}` → `{"id", "track"?,
/// "transcript"}` (kept already) or `{"id", "track"?, "job"}` (queued, or under way
/// already): a sound item's or a video's transcript (`track`: which of its sound tracks, from
/// 0; left out, the first), or a recording's mix's (`track` left out or `"mix"`) or one
/// track's (`track`: its number). `{"subjects": [{"id", "track"?}…],
/// …}` → `{"queued", "kept", "already", "refused", "full", "language", "model"}`.
pub const TRANSCRIBE: &str = "idn.library.transcribe";
/// `{"id", "track"?, "language"?}` → `{"id", "track"?, "transcript"}`, or `{"id",
/// "track"?, "job"}` while one is being made.
pub const TRANSCRIPT: &str = "idn.library.transcript";
/// `{"id", "track"?, "language"?}` → `{"id", "track"?, "removed": [{"track"?,
/// "language"}], "cancelled"}` (`"track": "all"`: every part of a recording or every
/// sound track of a file, and every job of it; `"language": "auto"`: the jobs asked as `auto` cancelled, nothing removed).
pub const TRANSCRIPT_REMOVE: &str = "idn.library.transcript_remove";
/// `{}` → `{"available", "jobs", "waiting", "settings", "models"}`.
pub const TRANSCRIPT_JOBS: &str = "idn.library.transcript_jobs";
/// `{"job"}` → `{"job"}`: a job stopped.
pub const TRANSCRIPT_CANCEL: &str = "idn.library.transcript_cancel";
/// `{"text", "whole_word"?, "language"?, "id"?, "in"?, "limit"?, "from"?}` →
/// `{"hits": [{"id", "track"?, "path", "title", "language", "model", "duration_ms",
/// "segments": [{"start_ms", "end_ms", "text"}]}], "next"}`.
pub const TRANSCRIPT_SEARCH: &str = "idn.library.transcript_search";

/// The requests that only read, or only stop work under way: answered while the library's
/// disk is away.
const READS: &[&str] = &[
    HELLO,
    CATALOG,
    THUMB,
    PROXY,
    LINK,
    JOB,
    ITEM,
    CHANGES,
    UPLOAD_STATE,
    TRASH,
    SPACE,
    SETS,
    SET_ENTRIES,
    SET_CHANGES,
    DUPLICATES,
    FONTS,
    REPLACED,
    RECORDING,
    RECORDING_LINK,
    RECORDING_PLAY,
    RECORDING_PEAKS,
    ARCHIVE_ORDER,
    ARCHIVE_CANCEL,
    ARCHIVE_STOP,
    ARCHIVE_STATUS,
    HOLD,
    RELEASE,
    LISTENED,
    TRANSCRIPT,
    TRANSCRIPT_JOBS,
    TRANSCRIPT_CANCEL,
    TRANSCRIPT_SEARCH,
];

/// The requests that change the index or the library's files, or queue work that does.
const CHANGING: &[&str] = &[
    DOWNLOAD,
    UPLOAD,
    REPLACE,
    DELETE,
    RESTORE,
    MARKS,
    SETTINGS,
    ROOTS,
    SET,
    MOVE,
    SET_MAKE,
    SET_CHANGE,
    SET_ITEMS,
    SET_DELETE,
    SET_ENTRY_MAKE,
    SET_ENTRY_CHANGE,
    SET_ENTRY_DELETE,
    SET_FOLDER_MAKE,
    SET_FOLDER_CHANGE,
    SET_FOLDER_DELETE,
    SET_LAYOUT,
    MERGE,
    ATTACH,
    DETACH,
    ITEM_DATA,
    KIND,
    REPLACED_RESTORE,
    RECORDING_PUT,
    RECORDING_HOLD,
    CHECK,
    ARCHIVE,
    ARCHIVE_COPY,
    ARCHIVE_FORGET_COPY,
    ARCHIVE_RESTORE,
    ARCHIVE_HOLD_UPLOADS,
    ARCHIVE_TAKE_OVER,
    PIN,
    UNPIN,
    PROTECT,
    UNPROTECT,
    TRANSCRIBE,
    TRANSCRIPT_REMOVE,
];

/// Whether request `v` of `kind` changes the index or the library's files (or queues work
/// that does): refused while the library's disk is away. A kind in neither list doesn't: it
/// is no request of the library's.
pub(crate) fn changes(kind: &str, v: &serde_json::Value) -> bool {
    debug_assert!(!(READS.contains(&kind) && CHANGING.contains(&kind)));
    match kind {
        // (Those that also only tell, by what they carry.)
        MARKS => v["how"] != "list",
        CHECK => v["how"] == "start",
        ROOTS => ["add", "remove", "share"].iter().any(|k| v[k].is_string()),
        SETTINGS => ["trash_days", "previews", "backup_switcher_recordings"]
            .iter()
            .any(|k| !v[k].is_null()),
        _ => CHANGING.contains(&kind),
    }
}

/// The changing requests that look at the caller's rights themselves: a viewer is let through
/// to them. A set's rights may name a viewer; a viewer lets go of a recording's lists; the
/// file put into a recording comes with who asks in its own form.
const OWN_RIGHTS: &[&str] = &[
    SET_MAKE,
    SET_CHANGE,
    SET_ITEMS,
    SET_DELETE,
    SET_ENTRY_MAKE,
    SET_ENTRY_CHANGE,
    SET_ENTRY_DELETE,
    SET_FOLDER_MAKE,
    SET_FOLDER_CHANGE,
    SET_FOLDER_DELETE,
    SET_LAYOUT,
    REPLACED_RESTORE,
    RECORDING_PUT,
    RECORDING_HOLD,
];

/// Whether a request of `kind` that only tells is refused with a site token that isn't good:
/// each of the library's, but an upload's state (its token is the upload's own) and a play link
/// (the token only names who plays: what plays goes on when it runs out).
pub(crate) fn token_looked_at(kind: &str) -> bool {
    !matches!(kind, UPLOAD_STATE | LINK) && (READS.contains(&kind) || CHANGING.contains(&kind))
}

/// Whether a changing request of `kind` is refused to every viewer.
pub(crate) fn not_for_viewers(kind: &str) -> bool {
    !OWN_RIGHTS.contains(&kind)
}

#[cfg(test)]
pub(crate) fn changing() -> &'static [&'static str] {
    CHANGING
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Every request is said to read or to change: a new one can't be left out.
    #[test]
    fn every_kind_is_marked_once() {
        let named: Vec<&str> = include_str!("kinds.rs")
            .lines()
            .filter(|l| l.starts_with("pub const "))
            .filter_map(|l| l.split('"').nth(1))
            .collect();
        assert!(named.len() > 60, "{}", named.len());
        for kind in &named {
            assert!(
                READS.contains(kind) != CHANGING.contains(kind),
                "{kind}: in one of the two lists"
            );
        }
        assert_eq!(named.len(), READS.len() + CHANGING.len());
    }

    /// Those that tell and change by what they carry.
    #[test]
    fn some_change_only_when_they_say_so() {
        let some = [
            (MARKS, json!({"how": "list"}), json!({"how": "add"})),
            (CHECK, json!({"how": "stop"}), json!({"how": "start"})),
            (ROOTS, json!({}), json!({"share": "NAS", "write": true})),
            (SETTINGS, json!({}), json!({"trash_days": 3})),
        ];
        for (kind, reads, writes) in some {
            assert!(!changes(kind, &reads), "{kind}");
            assert!(changes(kind, &writes), "{kind}");
        }
        assert!(!changes("idn.library.other", &json!({})));
    }
}
