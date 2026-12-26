//! Items beyond media (idn-extensions.md §E.12.11): which files the library takes, each
//! item's kind, items attached to others, programs' data on items, and fonts' names.
//! Requests: `kind`, `attach`, `detach`, `item_data`, `fonts` ([`crate::kinds`]).
//!
//! Media is always taken; any other file only where every file is taken (the library's own
//! folder; an indexed folder with its "all files" switch on). What isn't content is never
//! looked at: hidden names, the system's own files, editors' lock and temp files and
//! downloads not finished.

use crate::Item;
use crate::index::{self, FontNames, Index};
use crate::kinds;
use crate::merge::Rev;
use crate::server::{Caller, LibraryServer, entry_item};
use idn_common::code::LIBRARY_VIEWER;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::io;
use std::path::Path;

/// Whether the library's own folder takes every file (not only media).
pub const OWN_FOLDER_ALL_FILES: bool = true;

/// What an item may be.
pub const KINDS: [&str; 8] = [
    "video", "picture", "sound", "font", "document", "subtitle", "package", "other",
];

/// A font file read for its names: at most this many bytes (a bigger one isn't read).
pub const MAX_FONT_FILE: u64 = 64 * 1024 * 1024;

/// An attachment went into the trash together with its main item when it went at most
/// this many seconds from it, by the same (deleted with it, [`after_delete`]).
const TOGETHER_S: u64 = 2;

/// Names that are the system's own, never content (any case).
const SYSTEM_NAMES: [&str; 4] = [
    "desktop.ini",
    "thumbs.db",
    "$recycle.bin",
    "system volume information",
];

/// Endings of temp files and downloads not finished (any case).
/// (`.part.version`: what a file arriving from another machine is resumed by.)
const TEMP_ENDINGS: [&str; 5] = [".tmp", ".part", ".part.version", ".crdownload", ".ytdl"];

/// Whether a file or folder named `name` is looked at: not hidden (a leading `.`, which
/// takes in `.DS_Store` and editors' `.~lock…` files), not the system's own
/// (`desktop.ini`, `Thumbs.db`), not an editor's lock file (`~$…`), not a temp file or
/// a download not finished (`.tmp`, `.part`, `.crdownload`, `.ytdl`).
pub fn shown_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') || name.starts_with("~$") {
        return false;
    }
    let lower = name.to_lowercase();
    !SYSTEM_NAMES.contains(&lower.as_str()) && !TEMP_ENDINGS.iter().any(|e| lower.ends_with(e))
}

/// Whether a file named `name` becomes an item: media, or any file when `all_files`
/// (never one [`shown_name`] leaves out).
pub fn taken(name: &str, all_files: bool) -> bool {
    shown_name(name) && (all_files || crate::kind_of(name).is_some())
}

/// What a file named `name` is, by its ending: a media kind ([`crate::kind_of`]), else
/// `font`, `subtitle`, `document` or `package`, else `other`.
pub fn kind_by_name(name: &str) -> &'static str {
    if let Some(k) = crate::kind_of(name) {
        return k;
    }
    let Some((_, ext)) = name.rsplit_once('.') else {
        return "other";
    };
    match ext.to_ascii_lowercase().as_str() {
        "ttf" | "otf" | "ttc" | "otc" => "font",
        "srt" | "vtt" | "ass" | "ssa" | "sub" | "sbv" | "ttml" | "dfxp" | "scc" | "lrc" => {
            "subtitle"
        }
        "pdf" | "txt" | "md" | "rtf" | "doc" | "docx" | "odt" | "ppt" | "pptx" | "odp" | "key"
        | "xls" | "xlsx" | "ods" | "csv" | "json" | "xml" | "html" => "document",
        "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" => "package",
        _ => "other",
    }
}

/// Whether an upload may be named `name` (already made safe): any file the library's own
/// folder takes.
pub fn upload_name_ok(name: &str) -> bool {
    taken(name, true)
}

/// A font file's names, if it is one that can be read: its family and style (the
/// typographic ones where the file has them) and its weight. `None` for a file that isn't
/// a font, can't be read or is past [`MAX_FONT_FILE`]. (Of a collection, its first font.)
pub fn font_names(path: &Path) -> Option<FontNames> {
    use std::io::Read as _;
    let f = std::fs::File::open(path).ok()?;
    if f.metadata().ok()?.len() > MAX_FONT_FILE {
        return None;
    }
    let mut data = Vec::new();
    f.take(MAX_FONT_FILE).read_to_end(&mut data).ok()?;
    let face = ttf_parser::Face::parse(&data, 0).ok()?;
    use ttf_parser::name_id;
    let family = [name_id::TYPOGRAPHIC_FAMILY, name_id::FAMILY]
        .into_iter()
        .find_map(|id| face_name(&face, id))?;
    let style = [name_id::TYPOGRAPHIC_SUBFAMILY, name_id::SUBFAMILY]
        .into_iter()
        .find_map(|id| face_name(&face, id))
        .unwrap_or_else(|| "Regular".to_owned());
    Some(FontNames {
        family,
        style,
        weight: face.weight().to_number(),
    })
}

/// A font's names for a file put in the library with its SHA-256 already known (an
/// import, an upload, an item's new bytes), read from `file` when the item's `kind`
/// is `font`: the background reads them only with a hash it works out, which such an
/// item never needs. Read before the index is held (a font file is read whole).
pub(crate) fn names_if_font(kind: &str, file: &Path) -> Option<FontNames> {
    if kind == "font" {
        font_names(file)
    } else {
        None
    }
}

/// A font's name `id`: the English one where the file has it, else the first that reads
/// as text (names that don't decode are passed over).
fn face_name(face: &ttf_parser::Face<'_>, id: u16) -> Option<String> {
    let mut first = None;
    for n in face.names() {
        if n.name_id != id {
            continue;
        }
        let Some(text) = n.to_string() else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if n.platform_id == ttf_parser::PlatformId::Windows && n.language_id == 0x0409 {
            return Some(text.to_owned());
        }
        first.get_or_insert_with(|| text.to_owned());
    }
    first
}

/// Item `id` just deleted (by `by`) into the trash: the items attached to it go with it.
pub(crate) fn after_delete(ix: &mut Index, id: &str, by: &str) {
    let attached: Vec<String> = ix
        .attached
        .get(id)
        .map(|a| a.iter().cloned().collect())
        .unwrap_or_default();
    for a in attached {
        if let Err(e) = ix.move_to_trash(&a, by, "removed") {
            idn_open_protocol::log::log(&format!(
                "library: {a}, attached to {id}, not deleted with it: {e}"
            ));
        }
    }
}

/// Whether `t` went into the trash together with an item `by` put there at `at` (Unix
/// seconds): by the same, within [`TOGETHER_S`] of it, not merged into another.
pub(crate) fn went_together(t: &crate::index::Trashed, at: u64, by: &str) -> bool {
    t.merged.is_none() && t.by == by && t.at.abs_diff(at) <= TOGETHER_S
}

/// Item `id` just put back from the trash, where `by` had put it at `at` (Unix seconds):
/// the items attached to it that went into the trash with it come back with it (by the
/// same, within [`TOGETHER_S`] of it). One deleted on its own before, or merged into
/// another item, stays in the trash.
pub(crate) fn after_restore(ix: &mut Index, id: &str, at: u64, by: &str) {
    let attached: Vec<String> = ix
        .trash
        .values()
        .filter(|t| t.entry.attached_to.as_deref() == Some(id) && went_together(t, at, by))
        .map(|t| t.entry.id.clone())
        .collect();
    for a in attached {
        if let Err(e) = ix.restore(&a) {
            idn_open_protocol::log::log(&format!(
                "library: {a}, attached to {id}, not put back with it: {e}"
            ));
        }
    }
}

/// One of these requests, `None` when `kind` isn't one:
/// - `fonts {family?, style?}` → `{"items": [item…]}`: items of kind `font` whose names
///   hold those (any case);
/// - `kind {id, kind, rev?}` → the item: what it is, said by a program;
/// - `attach {id, to, role, rev?}` → the item: attached to item `to` with `role`;
/// - `detach {id, rev?}` → the item: its own again;
/// - `item_data {id, holder, data, rev?}` → the item: `holder`'s data on it (`null`
///   removes it).
///
/// A change sent with the `rev` it saw is refused when the item changed since
/// ([`index::changed_elsewhere`]); sent again with `overwrite`, a kind or data it replaces
/// is kept as a version ([`LibraryServer::replaced`]). A viewer changes nothing.
pub(crate) fn request(
    lib: &LibraryServer,
    who: &Caller,
    kind: &str,
    v: &Value,
) -> Option<Result<Value, String>> {
    if kind == kinds::FONTS {
        return Some(fonts(lib, v));
    }
    if !matches!(
        kind,
        kinds::KIND | kinds::ATTACH | kinds::DETACH | kinds::ITEM_DATA
    ) {
        return None;
    }
    if who.role == "viewer" {
        return Some(Err(LIBRARY_VIEWER.into()));
    }
    let s = |k: &str| v[k].as_str().unwrap_or("");
    if let Err(e) = lib.items_there(&[s("id"), s("to")]) {
        return Some(Err(e));
    }
    let by = who.label();
    Some(match kind {
        kinds::KIND => {
            let k = s("kind");
            // (A font's names read from its file first, without the index held.)
            let names = if k == "font" {
                lib.path_of(s("id")).and_then(|p| font_names(&p))
            } else {
                None
            };
            change(lib, v, Some(by.as_str()), |ix, id| {
                set_kind(ix, id, k, names)
            })
        }
        // (An attachment isn't given back by a version: none kept.)
        kinds::ATTACH => change(lib, v, None, |ix, id| attach(ix, id, s("to"), s("role"))),
        kinds::DETACH => change(lib, v, None, detach),
        _ => {
            let holder = s("holder").trim();
            if holder.is_empty() || holder.len() > index::MAX_HOLDER_NAME {
                return Some(Err(format!(
                    "holder: a name of up to {} characters",
                    index::MAX_HOLDER_NAME
                )));
            }
            let Some(data) = v.get("data") else {
                return Some(Err("data: JSON (null removes the holder's)".into()));
            };
            if let Err(e) = data_check(data) {
                return Some(Err(e));
            }
            change(lib, v, Some(by.as_str()), |ix, id| {
                put_data(ix, id, holder, data)
            })
        }
    })
}

/// Item `v["id"]` changed by `f` (given its id; it refuses before changing anything) with
/// the index held, and written: the item now. Refused, with the item as it is now, when
/// `v` carries a `rev` the item has moved on from; sent with `overwrite`, the item as it
/// was is kept as a version by `keep_by` when given.
fn change(
    lib: &LibraryServer,
    v: &Value,
    keep_by: Option<&str>,
    f: impl FnOnce(&mut Index, &str) -> Result<(), String>,
) -> Result<Value, String> {
    let meta = lib.meta();
    // (The facts locked before the index, as everywhere.)
    let facts = lib.known.facts.lock_ok();
    let mut ix = lib.index.lock_ok();
    let id = ix.resolve(v["id"].as_str().unwrap_or("")).to_owned();
    let Some(e) = ix.items.get(&id) else {
        return Err("no such item".into());
    };
    if !index::rev_ok(v, e.rev) {
        let now = entry_item(&ix, e, &meta, &facts).map_or(Value::Null, |i| i.to_json());
        return Err(index::changed_elsewhere(&now));
    }
    let kept = keep_by.and_then(|by| ix.keep_overwritten(&id, Rev::of(v), by));
    let r = f(&mut ix, &id);
    ix.settle_kept(kept);
    r?;
    lib.saved(&ix);
    let e = ix.items.get(&id).ok_or("no such item")?;
    entry_item(&ix, e, &meta, &facts)
        .map(|i| i.to_json())
        .ok_or_else(|| "no such item".to_owned())
}

/// Item `id` is `kind` (one of [`KINDS`]); a font with `names` read from its file.
fn set_kind(ix: &mut Index, id: &str, kind: &str, names: Option<FontNames>) -> Result<(), String> {
    let kind = *KINDS
        .iter()
        .find(|k| **k == kind)
        .ok_or_else(|| format!("kind: one of {}", KINDS.join(", ")))?;
    let e = ix.items.get_mut(id).ok_or("no such item")?;
    // (A recording is one by its folder: never said to be another kind.)
    if e.kind == crate::recording::KIND {
        return Err("a recording's kind is its own".into());
    }
    let font = if kind == "font" {
        names.or_else(|| e.font.clone())
    } else {
        None
    };
    if e.kind == kind && e.font == font {
        return Ok(());
    }
    e.kind = kind.to_owned();
    e.font = font;
    ix.note("changed", id);
    Ok(())
}

/// Whether `role` is an attachment's role: 1–32 of `a-z`, `0-9` and `-`.
fn role_ok(role: &str) -> bool {
    !role.is_empty()
        && role.len() <= 32
        && role
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Item `id` attached to item `to` as `role`: not to itself, not to an item that is
/// attached itself, and not while items are attached to it (one level only).
pub(crate) fn attach(ix: &mut Index, id: &str, to: &str, role: &str) -> Result<(), String> {
    if !role_ok(role) {
        return Err("role: 1–32 of a-z, 0-9 and - (\"subtitle\")".into());
    }
    let to = ix.resolve(to).to_owned();
    if to == id {
        return Err("to: an item can't be attached to itself".into());
    }
    match ix.items.get(&to) {
        None => return Err("to: no such item".into()),
        Some(m) if m.attached_to.is_some() => {
            return Err(
                "to: that item is attached to another itself (attach to that one instead)".into(),
            );
        }
        Some(_) => {}
    }
    if !ix.attachments_of(id).is_empty() {
        return Err("items are attached to it: detach those first".into());
    }
    let mut e = ix.items.get(id).cloned().ok_or("no such item")?;
    if e.attached_to.as_deref() == Some(to.as_str()) && e.role == role {
        return Ok(());
    }
    let before = e.attached_to.replace(to.clone());
    e.role = role.to_owned();
    // (Through `put`: the lookup of attachments follows.)
    ix.put(e);
    ix.note("changed", id);
    ix.note("changed", &to);
    if let Some(b) = before
        && b != to
        && ix.items.contains_key(&b)
    {
        ix.note("changed", &b);
    }
    Ok(())
}

/// Item `id` its own again (nothing when it isn't attached).
fn detach(ix: &mut Index, id: &str) -> Result<(), String> {
    let mut e = ix.items.get(id).cloned().ok_or("no such item")?;
    let Some(main) = e.attached_to.take() else {
        return Ok(());
    };
    e.role.clear();
    ix.put(e);
    ix.note("changed", id);
    if ix.items.contains_key(&main) {
        ix.note("changed", &main);
    }
    Ok(())
}

/// Whether `data` fits as a program's data (on an item, or a set's entry): at most
/// [`index::MAX_DATA`] bytes as JSON, lists and maps nested at most
/// [`index::MAX_DATA_DEPTH`] deep.
pub(crate) fn data_check(data: &Value) -> Result<(), String> {
    if data.to_string().len() > index::MAX_DATA {
        return Err(format!("data: at most {} bytes as JSON", index::MAX_DATA));
    }
    if depth(data) > index::MAX_DATA_DEPTH {
        return Err(format!(
            "data: lists and maps nested at most {} deep",
            index::MAX_DATA_DEPTH
        ));
    }
    Ok(())
}

/// How deep lists and maps nest in `v` (a plain value: 0).
pub(crate) fn depth(v: &Value) -> usize {
    match v {
        Value::Array(a) => 1 + a.iter().map(depth).max().unwrap_or(0),
        Value::Object(o) => 1 + o.values().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// `holder`'s data on item `id` set to `data` (`null`: removed); on the feed as
/// `data_changed` with the holder when it changed.
fn put_data(ix: &mut Index, id: &str, holder: &str, data: &Value) -> Result<(), String> {
    let e = ix.items.get_mut(id).ok_or("no such item")?;
    if !data.is_null() && !e.data.contains_key(holder) && e.data.len() >= index::MAX_DATA_HOLDERS {
        return Err(format!(
            "at most {} programs' data on one item",
            index::MAX_DATA_HOLDERS
        ));
    }
    let changed = if data.is_null() {
        e.data.remove(holder).is_some()
    } else {
        let text = data.to_string();
        e.data.insert(holder.to_owned(), text.clone()).as_ref() != Some(&text)
    };
    if changed {
        ix.note_with("data_changed", id, Some(json!({ "holder": holder })));
    }
    Ok(())
}

/// The items of kind `font`, those whose family and style hold `v`'s `family` and
/// `style` (any case; one asked for leaves out fonts whose names aren't read yet).
fn fonts(lib: &LibraryServer, v: &Value) -> Result<Value, String> {
    let want = |k: &str| {
        v[k].as_str()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
    };
    let (family, style) = (want("family"), want("style"));
    let holds = |got: Option<&str>, want: &Option<String>| {
        want.as_ref()
            .is_none_or(|w| got.is_some_and(|g| g.to_lowercase().contains(w.as_str())))
    };
    let meta = lib.meta();
    let facts = lib.known.facts.lock_ok();
    let ix = lib.index.lock_ok();
    let items: Vec<Value> = ix
        .items()
        .filter(|e| {
            e.kind == "font"
                && holds(e.font.as_ref().map(|f| f.family.as_str()), &family)
                && holds(e.font.as_ref().map(|f| f.style.as_str()), &style)
        })
        .filter_map(|e| entry_item(&ix, e, &meta, &facts))
        .map(|i| i.to_json())
        .collect();
    Ok(json!({ "items": items }))
}

impl crate::Library {
    /// Attaches item `id` to item `to` as `role` (1–32 of `a-z`, `0-9`, `-`:
    /// `subtitle`): it then follows that item (sets, pins, backup, delete and restore).
    /// `seen`: the item's revision as last seen (refused with `changed_elsewhere` when it
    /// moved on, unless it overwrites; [`Rev::default`]: the latest wins). The item now.
    pub fn attach(&self, id: &str, to: &str, role: &str, seen: Rev) -> io::Result<Item> {
        self.item_change(
            kinds::ATTACH,
            json!({"id": id, "to": to, "role": role}),
            seen,
        )
    }

    /// Item `id` its own again (`seen` as for [`attach`](Self::attach)). The item now.
    pub fn detach(&self, id: &str, seen: Rev) -> io::Result<Item> {
        self.item_change(kinds::DETACH, json!({ "id": id }), seen)
    }

    /// `holder`'s data on item `id` (any JSON, at most 8 KB as text; `null` removes it;
    /// `seen` as for [`attach`](Self::attach)). The item now.
    pub fn item_data(&self, id: &str, holder: &str, data: &Value, seen: Rev) -> io::Result<Item> {
        self.item_change(
            kinds::ITEM_DATA,
            json!({"id": id, "holder": holder, "data": data}),
            seen,
        )
    }

    /// Says what item `id` is: `video`, `picture`, `sound`, `font`, `document`,
    /// `subtitle`, `package` or `other` (not guessed from its file's ending; `seen` as for
    /// [`attach`](Self::attach)). The item now.
    pub fn set_kind(&self, id: &str, kind: &str, seen: Rev) -> io::Result<Item> {
        self.item_change(kinds::KIND, json!({"id": id, "kind": kind}), seen)
    }

    /// The library's fonts, those whose family and style hold `family` and `style` (any
    /// case) when given.
    pub fn fonts(&self, family: Option<&str>, style: Option<&str>) -> io::Result<Vec<Item>> {
        let v = self.ask_json(
            kinds::FONTS,
            json!({"family": family, "style": style})
                .to_string()
                .as_bytes(),
        )?;
        Ok(v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Item::from_json)
            .collect())
    }

    /// Request `kind` with `v`'s fields and `seen`'s (`"rev"`, `"overwrite"`): the item
    /// now.
    fn item_change(&self, kind: &str, mut v: Value, seen: Rev) -> io::Result<Item> {
        v["rev"] = json!(seen.rev);
        v["overwrite"] = json!(seen.overwrite);
        let v = self.ask_json(kind, v.to_string().as_bytes())?;
        Item::from_json(&v).ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }
}

#[cfg(test)]
mod tests;
