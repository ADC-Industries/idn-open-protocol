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
/// import, an upload, a file fetched for sync), read from `file` when the item's `kind`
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

/// Item `id` just put back from the trash, where `by` had put it at `at` (Unix seconds):
/// the items attached to it that went into the trash with it come back with it (by the
/// same, within [`TOGETHER_S`] of it). One deleted on its own before, or merged into
/// another item, stays in the trash.
pub(crate) fn after_restore(ix: &mut Index, id: &str, at: u64, by: &str) {
    let attached: Vec<String> = ix
        .trash
        .values()
        .filter(|t| {
            t.merged.is_none()
                && t.entry.attached_to.as_deref() == Some(id)
                && t.by == by
                && t.at.abs_diff(at) <= TOGETHER_S
        })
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
        return Some(Err("a viewer can't change items".into()));
    }
    let s = |k: &str| v[k].as_str().unwrap_or("");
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
    let facts = lib.facts.lock_ok();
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
fn attach(ix: &mut Index, id: &str, to: &str, role: &str) -> Result<(), String> {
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
    let facts = lib.facts.lock_ok();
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
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A request as a caller of `role`.
    fn ask(s: &LibraryServer, role: &str, kind: &str, v: Value) -> Result<Value, String> {
        let who = Caller {
            role: role.into(),
            ..Default::default()
        };
        request(s, &who, kind, &v).expect("one of these requests")
    }

    /// Waits for every item's SHA-256 (the background's hashing raises revisions).
    fn hashed(s: &LibraryServer) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let left = s.index.lock_ok().unhashed().len();
            if left == 0 {
                return;
            }
            assert!(Instant::now() < end, "never hashed");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The feed's events after `since`: (kind, id).
    fn events(s: &LibraryServer, since: u64) -> Vec<(&'static str, String)> {
        let (ch, _, _) = s.changes(since, Duration::ZERO);
        ch.into_iter().map(|c| (c.kind, c.id)).collect()
    }

    /// A small font with names and a weight, as a font file holds them (only the tables
    /// a reader needs).
    fn test_font(names: &[(u16, &str)], weight: u16) -> Vec<u8> {
        fn be16(v: &mut Vec<u8>, x: u16) {
            v.extend_from_slice(&x.to_be_bytes());
        }
        fn be32(v: &mut Vec<u8>, x: u32) {
            v.extend_from_slice(&x.to_be_bytes());
        }
        // OS/2, version 4: the weight at 4.
        let mut os2 = vec![0u8; 96];
        os2[0..2].copy_from_slice(&4u16.to_be_bytes());
        os2[4..6].copy_from_slice(&weight.to_be_bytes());
        let mut head = vec![0u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        let mut hhea = vec![0u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        hhea[34..36].copy_from_slice(&1u16.to_be_bytes());
        let mut maxp = Vec::new();
        be32(&mut maxp, 0x0000_5000);
        be16(&mut maxp, 1);
        // The names: Windows, Unicode, English (United States).
        let mut name = Vec::new();
        let mut strings = Vec::new();
        be16(&mut name, 0);
        be16(&mut name, names.len() as u16);
        be16(&mut name, (6 + 12 * names.len()) as u16);
        for &(id, text) in names {
            let utf16: Vec<u8> = text.encode_utf16().flat_map(|c| c.to_be_bytes()).collect();
            for x in [3, 1, 0x0409, id, utf16.len() as u16, strings.len() as u16] {
                be16(&mut name, x);
            }
            strings.extend_from_slice(&utf16);
        }
        name.extend_from_slice(&strings);
        // (Sorted by tag, as a font's table of tables is.)
        let tables: [(&[u8; 4], Vec<u8>); 5] = [
            (b"OS/2", os2),
            (b"head", head),
            (b"hhea", hhea),
            (b"maxp", maxp),
            (b"name", name),
        ];
        let start = 12 + 16 * tables.len();
        let mut font = Vec::new();
        be32(&mut font, 0x0001_0000);
        be16(&mut font, tables.len() as u16);
        be16(&mut font, 64);
        be16(&mut font, 2);
        be16(&mut font, 16);
        let mut body = Vec::new();
        for (tag, data) in &tables {
            font.extend_from_slice(&tag[..]);
            be32(&mut font, 0);
            be32(&mut font, (start + body.len()) as u32);
            be32(&mut font, data.len() as u32);
            body.extend_from_slice(data);
            while body.len() % 4 != 0 {
                body.push(0);
            }
        }
        font.extend_from_slice(&body);
        font
    }

    #[test]
    fn which_files_and_their_kinds() {
        for n in [
            ".DS_Store",
            ".hidden.mp4",
            ".~lock.Notes.odt#",
            "desktop.ini",
            "Desktop.INI",
            "Thumbs.db",
            "~$Notes.docx",
            "draft.tmp",
            "Clip.mp4.part",
            "Clip.mp4.part.version",
            "setup.crdownload",
            "video.ytdl",
            "$RECYCLE.BIN",
            "",
        ] {
            assert!(!shown_name(n), "{n}");
            assert!(!taken(n, true), "{n}");
            assert!(!upload_name_ok(n), "{n}");
        }
        for n in ["Sunday", "Notes.pdf", "Welcome.mp4", "README"] {
            assert!(shown_name(n), "{n}");
        }
        // Media always; other files only where every file is taken.
        assert!(taken("Welcome.mp4", false) && taken("Welcome.mp4", true));
        assert!(!taken("Notes.pdf", false) && taken("Notes.pdf", true));
        assert!(!taken("README", false) && taken("README", true));
        assert!(upload_name_ok("Notes.pdf") && upload_name_ok("Font.otf"));
        for (n, k) in [
            ("a.mp4", "video"),
            ("a.PNG", "picture"),
            ("a.wav", "sound"),
            ("a.ttf", "font"),
            ("a.OTF", "font"),
            ("a.ttc", "font"),
            ("a.otc", "font"),
            ("a.srt", "subtitle"),
            ("a.vtt", "subtitle"),
            ("a.ass", "subtitle"),
            ("a.lrc", "subtitle"),
            ("a.scc", "subtitle"),
            ("a.pdf", "document"),
            ("a.docx", "document"),
            ("a.key", "document"),
            ("a.pptx", "document"),
            ("a.csv", "document"),
            ("a.html", "document"),
            ("a.zip", "package"),
            ("a.7z", "package"),
            ("a.tar", "package"),
            ("a.tgz", "package"),
            ("a.exe", "other"),
            ("README", "other"),
        ] {
            assert_eq!(kind_by_name(n), k, "{n}");
            assert!(KINDS.contains(&k));
        }
        const { assert!(OWN_FOLDER_ALL_FILES) };
    }

    #[test]
    fn kinds_attachments_and_programs_data() {
        let base = idn_common::testing::TempDir::new("lib-filekinds");
        let (dir, nas) = (base.join("library"), base.join("nas"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&nas).unwrap();
        for (f, b) in [
            ("Welcome.mp4", "video bytes"),
            ("Welcome.srt", "1\n00:00:01,000 --> 00:00:02,000\nHello\n"),
            ("Notes.pdf", "%PDF-1.4 notes"),
            (".hidden.mp4", "x"),
            ("~$Notes.docx", "x"),
            ("draft.tmp", "x"),
            ("Thumbs.db", "x"),
            ("desktop.ini", "x"),
            ("Clip.mp4.part", "x"),
        ] {
            std::fs::write(dir.join(f), b).unwrap();
        }
        std::fs::write(nas.join("Song.mp3"), b"sound").unwrap();
        std::fs::write(nas.join("Chords.pdf"), b"%PDF chords").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let mut paths: Vec<String> = s.index.lock_ok().items().map(|e| e.path.clone()).collect();
        paths.sort();
        assert_eq!(paths, ["Notes.pdf", "Welcome.mp4", "Welcome.srt"]);
        // An indexed folder: media only, every file once its switch is on.
        s.add_root("NAS", &nas).unwrap();
        assert!(s.id_of("@NAS/Song.mp3").is_some());
        assert!(s.id_of("@NAS/Chords.pdf").is_none());
        {
            let mut ix = s.index.lock_ok();
            ix.roots.get_mut("NAS").unwrap().all_files = true;
            ix.rescan();
        }
        assert_eq!(
            s.item(&s.id_of("@NAS/Chords.pdf").unwrap()).unwrap().kind,
            "document"
        );
        hashed(&s);

        let (video, srt, pdf) = (
            s.id_of("Welcome.mp4").unwrap(),
            s.id_of("Welcome.srt").unwrap(),
            s.id_of("Notes.pdf").unwrap(),
        );
        let kind = |id: &str| s.item(id).unwrap().kind;
        assert_eq!(
            (kind(&video), kind(&srt), kind(&pdf)),
            (
                "video".to_owned(),
                "subtitle".to_owned(),
                "document".to_owned()
            )
        );

        // Attached: the subtitles to the video.
        let since = s.index.lock_ok().seq();
        let op = |kind: &str, v: Value| ask(&s, "operator", kind, v);
        assert!(
            op(
                kinds::ATTACH,
                json!({"id": srt, "to": video, "role": "Sub Title"})
            )
            .is_err()
        );
        assert!(op(kinds::ATTACH, json!({"id": srt, "to": video, "role": ""})).is_err());
        assert!(
            op(
                kinds::ATTACH,
                json!({"id": srt, "to": "0123456789abcdef", "role": "subtitle"})
            )
            .is_err()
        );
        assert!(
            op(
                kinds::ATTACH,
                json!({"id": srt, "to": srt, "role": "subtitle"})
            )
            .is_err()
        );
        assert!(
            ask(
                &s,
                "viewer",
                kinds::ATTACH,
                json!({"id": srt, "to": video, "role": "subtitle"})
            )
            .is_err()
        );
        let it = op(
            kinds::ATTACH,
            json!({"id": srt, "to": video, "role": "subtitle"}),
        )
        .unwrap();
        assert_eq!(
            (it["attached_to"].as_str(), it["role"].as_str()),
            (Some(video.as_str()), Some("subtitle"))
        );
        let main = s.item(&video).unwrap();
        assert_eq!(main.attachments.len(), 1);
        assert_eq!(
            (
                main.attachments[0].id.as_str(),
                main.attachments[0].role.as_str()
            ),
            (srt.as_str(), "subtitle")
        );
        let ev = events(&s, since);
        assert!(
            ev.contains(&("changed", srt.clone())) && ev.contains(&("changed", video.clone())),
            "{ev:?}"
        );
        // Not to an attached item, and not an item with attachments of its own.
        assert!(
            op(
                kinds::ATTACH,
                json!({"id": pdf, "to": srt, "role": "notes"})
            )
            .is_err()
        );
        assert!(
            op(
                kinds::ATTACH,
                json!({"id": video, "to": pdf, "role": "notes"})
            )
            .is_err()
        );

        // Deleted with its main item, and put back with it.
        s.delete(&video, "Presenter", None).unwrap();
        {
            let ix = s.index.lock_ok();
            assert!(ix.trash.contains_key(&video) && ix.trash.contains_key(&srt));
            assert!(ix.get(&srt).is_none());
        }
        assert!(!dir.join("Welcome.srt").exists());
        s.restore(&video).unwrap();
        {
            let ix = s.index.lock_ok();
            assert!(ix.trash.is_empty());
            assert_eq!(
                ix.get(&srt).unwrap().attached_to.as_deref(),
                Some(video.as_str())
            );
        }
        assert!(dir.join("Welcome.srt").is_file() && dir.join("Welcome.mp4").is_file());
        assert_eq!(s.item(&video).unwrap().attachments.len(), 1);

        // Detached, with the revision it saw: an older one is refused with the item now.
        let rev = s.item(&srt).unwrap().rev;
        let e = op(kinds::DETACH, json!({"id": srt, "rev": rev + 7})).unwrap_err();
        let (word, now) = e.split_once(' ').unwrap();
        assert_eq!(word, index::CHANGED_ELSEWHERE);
        let now: Value = serde_json::from_str(now).unwrap();
        assert_eq!(
            (now["id"].as_str(), now["rev"].as_u64()),
            (Some(srt.as_str()), Some(rev))
        );
        let it = op(kinds::DETACH, json!({"id": srt, "rev": rev})).unwrap();
        assert!(it["attached_to"].is_null());
        assert!(it["rev"].as_u64().unwrap() > rev);
        assert!(s.item(&video).unwrap().attachments.is_empty());
        // Sent again with the older one, to overwrite: done.
        assert!(
            op(
                kinds::DETACH,
                json!({"id": srt, "rev": rev, "overwrite": true})
            )
            .is_ok()
        );

        // Programs' data: kept, limited, removed; on the feed with the holder.
        let since = s.index.lock_ok().seq();
        let it = op(
            kinds::ITEM_DATA,
            json!({"id": pdf, "holder": "show-app", "data": {"page": 3}}),
        )
        .unwrap();
        assert_eq!(it["data"]["show-app"]["page"], 3);
        assert_eq!(s.item(&pdf).unwrap().data["show-app"], json!({"page": 3}));
        let (ch, _, _) = s.changes(since, Duration::ZERO);
        let d = ch
            .iter()
            .find(|c| c.kind == "data_changed")
            .expect("data_changed");
        assert_eq!(d.id, pdf);
        assert_eq!(crate::server::event_json(d)["holder"], "show-app");
        let big = json!("x".repeat(index::MAX_DATA));
        assert!(
            op(
                kinds::ITEM_DATA,
                json!({"id": pdf, "holder": "show-app", "data": big})
            )
            .is_err()
        );
        let fits = json!("x".repeat(index::MAX_DATA - 2));
        assert!(
            op(
                kinds::ITEM_DATA,
                json!({"id": pdf, "holder": "big", "data": fits})
            )
            .is_ok()
        );
        assert!(
            op(
                kinds::ITEM_DATA,
                json!({"id": pdf, "holder": "", "data": 1})
            )
            .is_err()
        );
        let long = "h".repeat(index::MAX_HOLDER_NAME + 1);
        assert!(
            op(
                kinds::ITEM_DATA,
                json!({"id": pdf, "holder": long, "data": 1})
            )
            .is_err()
        );
        assert!(op(kinds::ITEM_DATA, json!({"id": pdf, "holder": "show-app"})).is_err());
        assert!(
            ask(
                &s,
                "viewer",
                kinds::ITEM_DATA,
                json!({"id": pdf, "holder": "x", "data": 1})
            )
            .is_err()
        );
        op(
            kinds::ITEM_DATA,
            json!({"id": pdf, "holder": "show-app", "data": null}),
        )
        .unwrap();
        op(
            kinds::ITEM_DATA,
            json!({"id": pdf, "holder": "big", "data": null}),
        )
        .unwrap();
        assert!(s.item(&pdf).unwrap().data.is_empty());

        // What it is, said by a program.
        assert!(op(kinds::KIND, json!({"id": pdf, "kind": "spreadsheet"})).is_err());
        let it = op(kinds::KIND, json!({"id": pdf, "kind": "package"})).unwrap();
        assert_eq!(it["kind"], "package");
        assert_eq!(kind(&pdf), "package");
        let rev = s.item(&pdf).unwrap().rev;
        let e = op(
            kinds::KIND,
            json!({"id": pdf, "kind": "other", "rev": rev - 1}),
        )
        .unwrap_err();
        assert!(e.starts_with(index::CHANGED_ELSEWHERE));
        assert_eq!(kind(&pdf), "package");
        // Kept through a restart.
        s.close().unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        assert_eq!(s.item(&pdf).unwrap().kind, "package");
        assert_eq!(s.index.lock_ok().get(&srt).unwrap().attached_to, None);
        drop(s);
    }

    #[test]
    fn font_names_and_the_fonts_request() {
        let base = idn_common::testing::TempDir::new("lib-fonts");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        let probe = test_font(
            &[
                (1, "Probe Sans Black"),
                (2, "Regular"),
                (16, "Probe Sans"),
                (17, "Black"),
            ],
            900,
        );
        std::fs::write(dir.join("Probe.ttf"), &probe).unwrap();
        std::fs::write(dir.join("Other.otf"), b"not a font at all").unwrap();
        std::fs::write(dir.join("Junk.ttc"), b"nor this").unwrap();
        std::fs::write(dir.join("Clip.mp4"), b"video").unwrap();
        // Read from the file: the typographic names first.
        assert_eq!(
            font_names(&dir.join("Probe.ttf")),
            Some(FontNames {
                family: "Probe Sans".into(),
                style: "Black".into(),
                weight: 900,
            })
        );
        // Only the older names: those.
        let plain = base.join("plain.ttf");
        std::fs::write(&plain, test_font(&[(1, "Plain Serif"), (2, "Italic")], 400)).unwrap();
        assert_eq!(
            font_names(&plain),
            Some(FontNames {
                family: "Plain Serif".into(),
                style: "Italic".into(),
                weight: 400,
            })
        );
        assert_eq!(font_names(&dir.join("Other.otf")), None);
        assert_eq!(font_names(&dir.join("Clip.mp4")), None);
        assert_eq!(font_names(&dir.join("missing.ttf")), None);

        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let (probe_id, other, junk) = (
            s.id_of("Probe.ttf").unwrap(),
            s.id_of("Other.otf").unwrap(),
            s.id_of("Junk.ttc").unwrap(),
        );
        // (Names that can't be read from a file are not read over these.)
        s.index.lock_ok().items.get_mut(&other).unwrap().font = Some(FontNames {
            family: "Serif Text".into(),
            style: "Italic".into(),
            weight: 400,
        });
        // The background reads a font's names with its hash.
        let end = Instant::now() + Duration::from_secs(10);
        while s.item(&probe_id).unwrap().font.is_none() {
            assert!(Instant::now() < end, "font names never read");
            std::thread::sleep(Duration::from_millis(50));
        }
        let ids = |v: Value| -> Vec<String> {
            let mut ids: Vec<String> = ask(&s, "viewer", kinds::FONTS, v).unwrap()["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["id"].as_str().unwrap().to_owned())
                .collect();
            ids.sort();
            ids
        };
        let mut all = vec![probe_id.clone(), other.clone(), junk.clone()];
        all.sort();
        assert_eq!(ids(json!({})), all);
        assert_eq!(
            ids(json!({"family": "probe"})),
            std::slice::from_ref(&probe_id)
        );
        assert_eq!(
            ids(json!({"style": "ITALIC"})),
            std::slice::from_ref(&other)
        );
        assert_eq!(
            ids(json!({"family": "sans", "style": "black"})),
            std::slice::from_ref(&probe_id)
        );
        assert!(ids(json!({"family": "Gothic"})).is_empty());
        // A font said to be something else is no longer one; said to be a font again, its
        // names are read from its file.
        ask(
            &s,
            "operator",
            kinds::KIND,
            json!({"id": probe_id, "kind": "other"}),
        )
        .unwrap();
        assert!(s.item(&probe_id).unwrap().font.is_none());
        assert!(!ids(json!({})).contains(&probe_id));
        let it = ask(
            &s,
            "operator",
            kinds::KIND,
            json!({"id": probe_id, "kind": "font"}),
        )
        .unwrap();
        assert_eq!(it["font"]["family"], "Probe Sans");
        assert_eq!(it["font"]["weight"], 900);
        drop(s);
    }

    /// A font taken in with [`LibraryServer::import`] (its SHA-256 known at once, never
    /// hashed in the background) gets its names as one found in the folder does: in its
    /// entry, the item, the fonts request, and after the library is opened again.
    #[test]
    fn an_imported_font_gets_its_names() {
        let base = idn_common::testing::TempDir::new("lib-fonts-import");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        let file = base.join("Probe.ttf");
        std::fs::write(&file, test_font(&[(1, "Probe Sans"), (2, "Bold")], 700)).unwrap();
        let want = FontNames {
            family: "Probe Sans".into(),
            style: "Bold".into(),
            weight: 700,
        };
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let e = s.import(&file, "Fonts", true).unwrap();
        assert_eq!(e.kind, "font");
        assert_eq!(e.font.as_ref(), Some(&want));
        let check = |s: &LibraryServer| {
            assert_eq!(s.item(&e.id).unwrap().font.as_ref(), Some(&want));
            let got = ask(s, "viewer", kinds::FONTS, json!({"family": "probe"})).unwrap();
            let items = got["items"].as_array().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0]["id"], e.id.as_str());
            assert_eq!(items[0]["font"]["family"], "Probe Sans");
            assert_eq!(items[0]["font"]["style"], "Bold");
            assert_eq!(items[0]["font"]["weight"], 700);
        };
        check(&s);
        // (A look at the folder changes nothing of them.)
        s.rescan();
        check(&s);
        s.close().unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        check(&s);
        drop(s);
    }

    /// A font the index holds without names (added before they were read at once) gets
    /// them from its file a little after, with nothing asked.
    #[test]
    fn a_font_held_without_names_gets_them() {
        let base = idn_common::testing::TempDir::new("lib-fonts-heal");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        let file = base.join("Probe.ttf");
        std::fs::write(&file, test_font(&[(1, "Probe Sans"), (2, "Bold")], 700)).unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let id = s.import(&file, "Fonts", true).unwrap().id;
        s.index.lock_ok().items.get_mut(&id).unwrap().font = None;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while s.item(&id).unwrap().font.is_none() {
            assert!(std::time::Instant::now() < until, "the names never came");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(s.item(&id).unwrap().font.unwrap().family, "Probe Sans");
        drop(s);
    }

    /// A font fetched by sync gets its names from its file once it arrives, though the
    /// campus it came from sent none (it never read them).
    #[test]
    fn a_font_fetched_by_sync_gets_its_names_from_its_file() {
        let base = idn_common::testing::TempDir::new("lib-fonts-sync");
        let (la, lb, place, files) = (
            base.join("north"),
            base.join("south"),
            base.join("place"),
            base.join("files"),
        );
        for d in [&la, &lb, &place, &files] {
            std::fs::create_dir_all(d).unwrap();
        }
        let file = files.join("Probe.ttf");
        std::fs::write(&file, test_font(&[(1, "Probe Sans"), (2, "Bold")], 700)).unwrap();
        let folder = place.to_str().unwrap();
        let a = LibraryServer::open(&la, "North").unwrap();
        let b = LibraryServer::open(&lb, "South").unwrap();
        // (The disk's free room not looked at for the file fetched.)
        b.sync.set_keep_free(0);
        let f = a.import(&file, "", true).unwrap().id;
        a.index.lock_ok().items.get_mut(&f).unwrap().font = None;
        let top = a
            .local(&json!({"op": "set_make", "name": "Titles"}))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        a.local(&json!({"op": "set_items", "id": top, "how": "set", "ids": [f]}))
            .unwrap();
        a.sync_options(None, None, Some(folder), None).unwrap();
        b.sync_options(None, None, Some(folder), None).unwrap();
        a.sync_set(&top, "publish").unwrap();
        b.sync_set(&top, "take").unwrap();
        let round = |s: &LibraryServer| {
            s.sync.step(&s.index, &|ix| s.saved(ix)).unwrap();
            s.sync.files_step(&s.index, &|ix| s.saved(ix)).unwrap();
            s.sync.step(&s.index, &|ix| s.saved(ix)).unwrap();
        };
        round(&a);
        round(&b);
        let it = b.item(&f).unwrap();
        assert!(!it.away, "the font never arrived");
        assert_eq!(
            it.font,
            Some(FontNames {
                family: "Probe Sans".into(),
                style: "Bold".into(),
                weight: 700,
            })
        );
        drop(a);
        drop(b);
    }

    /// A main item put back from the trash brings back only the attachments that went in
    /// with it: not one deleted on its own before (by another, or by the same a minute
    /// earlier). Those come back on their own, attached again.
    #[test]
    fn only_attachments_deleted_with_their_item_come_back_with_it() {
        let base = idn_common::testing::TempDir::new("lib-filekinds-restore");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["Welcome.mp4", "Welcome.srt", "Welcome.lrc", "Welcome.vtt"] {
            std::fs::write(dir.join(f), format!("the bytes of {f}")).unwrap();
        }
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let id = |p: &str| s.id_of(p).unwrap();
        let (video, srt, lrc, vtt) = (
            id("Welcome.mp4"),
            id("Welcome.srt"),
            id("Welcome.lrc"),
            id("Welcome.vtt"),
        );
        for (x, role) in [
            (&srt, "subtitle"),
            (&lrc, "lyric-timing"),
            (&vtt, "captions"),
        ] {
            ask(
                &s,
                "operator",
                kinds::ATTACH,
                json!({"id": x, "to": video, "role": role}),
            )
            .unwrap();
        }
        // One deleted on its own by another; one by the same, a minute before.
        s.delete(&lrc, "Other", None).unwrap();
        s.delete(&vtt, "Presenter", None).unwrap();
        s.index.lock_ok().trash.get_mut(&vtt).unwrap().at -= 60;
        // The video deleted: its subtitles go with it.
        s.delete(&video, "Presenter", None).unwrap();
        {
            let ix = s.index.lock_ok();
            for x in [&video, &srt, &lrc, &vtt] {
                assert!(ix.trash.contains_key(x.as_str()), "{x}");
            }
        }
        // Put back: the subtitles with it; the other two stay in the trash.
        s.restore(&video).unwrap();
        {
            let ix = s.index.lock_ok();
            assert_eq!(
                ix.get(&srt).unwrap().attached_to.as_deref(),
                Some(video.as_str())
            );
            assert!(ix.get(&lrc).is_none() && ix.get(&vtt).is_none());
            assert!(ix.trash.contains_key(&lrc) && ix.trash.contains_key(&vtt));
            assert!(!ix.trash.contains_key(&srt));
        }
        assert!(dir.join("Welcome.srt").is_file() && !dir.join("Welcome.lrc").exists());
        assert_eq!(s.item(&video).unwrap().attachments.len(), 1);
        // Each put back on its own: attached again.
        s.restore(&lrc).unwrap();
        s.restore(&vtt).unwrap();
        assert_eq!(s.item(&video).unwrap().attachments.len(), 3);
        drop(s);
    }
}
