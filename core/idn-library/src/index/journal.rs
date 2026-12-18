//! The index's files: a snapshot ([`super::INDEX_FILE`]) and a journal of what changed
//! since ([`JOURNAL_FILE`]), each record the whole state then of one item, set, alias,
//! holder's marks or setting (or that it went), or a holder's marks added or taken away,
//! or the parts of one set that changed ([`set_parts`]). The journal is read after the
//! snapshot, in order, at every load, and folded into the snapshot once long
//! ([`FOLD_LINES`], [`FOLD_BYTES`]), at the first write after a load that read one, and at
//! the library's close.
//!
//! A set already in the files is written as its parts that changed, so a change to one
//! entry of a large set writes that entry, not the set: its head (name, parent, holder,
//! child sets, rights, `rev`, `layout_at`, `layout_by`), its media items' order, and each
//! entry, folder and layout list changed (a list with its order's time and the time each
//! of its ids was put there), or that one went. A set new to the files, or one changed in
//! most of its parts, is written whole. Which sets changed, and in which parts, is noted
//! as they change ([`super::Sets`]): a write looks at no other set, nor at other parts of
//! one. So the journal grows with what changed, and is folded by its own length as before.
//!
//! Records are CBOR ([`super::cbor`]: numbered field names, ids and SHA-256s as bytes),
//! each framed by its length and a CRC-32: a record cut short or damaged (the machine
//! stopped mid-write) is found, and it and anything after it left out. Each file starts
//! with its own 8 bytes ([`INDEX_MAGIC`], [`JOURNAL_MAGIC`]). An index kept before this
//! form (`index.json` and its JSON-lines journal) is read once and written in this form at
//! the next write; `index.json` is kept beside as `index.json.old`.
//!
//! Records hold whole states, so reading the journal again over a newer snapshot (a fold
//! cut between writing the snapshot and removing the journal) ends in the same index. A
//! set's parts too: each is the whole state of the thing it names (an entry, a folder, a
//! list, the head), and each thing of a set is in one kind of part only (when an id was
//! put in its list: in that list's part), so after the journal every thing it names holds
//! its last state and every other one is as the newer snapshot has it, which is as it was
//! when the journal ended.
//! A set whose parts were read is settled once at the end ([`Set::settle`], as a set read
//! whole is); one gone (its parts read over a snapshot written after it went) is passed
//! over, the record that took it away coming later.
//!
//! What was written is kept beside the index ([`Written`]): a write compares the index
//! with it and writes only what differs. (Not an embedded database: those aren't safe on
//! a network share, where a library may live.)

use super::{
    Entry, Index, META_DIR, Replaced, Rights, Set, SetEntry, SetFolder, Sets, Touch, Trashed,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Write as _};
use std::path::PathBuf;

/// The journal's file in the library's [`META_DIR`].
pub const JOURNAL_FILE: &str = "index.log";
/// The journal of an index kept as JSON (read once, to bring it over).
pub const OLD_JOURNAL_FILE: &str = "index.journal";
/// The first bytes of the snapshot's file…
pub const INDEX_MAGIC: &[u8; 8] = b"IDNINDX1";
/// …and of the journal's.
pub const JOURNAL_MAGIC: &[u8; 8] = b"IDNJRNL1";
/// The journal is folded into the snapshot once it has this many records…
const FOLD_LINES: usize = 5_000;
/// …or this many bytes.
const FOLD_BYTES: u64 = 2 * 1024 * 1024;
/// A record longer than this is damage, not a record.
const MAX_RECORD: usize = 1 << 30;

/// `v` as a framed record: its length and CRC-32 (each 4 bytes, little-endian), then its
/// CBOR.
fn frame(v: &Value) -> Vec<u8> {
    let body = super::cbor::encode(v);
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// The framed records in `b` from `at` on, as far as they are whole and sound, and where
/// reading stopped (`b.len()` when all were).
fn unframe(b: &[u8], mut at: usize) -> (Vec<Value>, usize) {
    let mut out = Vec::new();
    while at < b.len() {
        let Some(h) = b.get(at..at + 8) else { break };
        let len = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize;
        let crc = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
        if len > MAX_RECORD {
            break;
        }
        let Some(body) = b.get(at + 8..at + 8 + len) else {
            break;
        };
        if crc32fast::hash(body) != crc {
            break;
        }
        let Some(v) = super::cbor::decode(body) else {
            break;
        };
        out.push(v);
        at += 8 + len;
    }
    (out, at)
}

/// The snapshot's file's bytes for `v`.
pub(super) fn snapshot_bytes(v: &Value) -> Vec<u8> {
    let mut out = INDEX_MAGIC.to_vec();
    out.extend_from_slice(&frame(v));
    out
}

/// The snapshot in a snapshot file's bytes, if they are one, whole and sound.
pub(super) fn read_snapshot(b: &[u8]) -> Option<Value> {
    let rest = b.strip_prefix(INDEX_MAGIC.as_slice())?;
    let (mut vs, end) = unframe(rest, 0);
    (vs.len() == 1 && end == rest.len()).then(|| vs.remove(0))
}

/// The index as its files hold it now.
#[derive(Debug, Default, Clone)]
pub(crate) struct Written {
    /// Whether the files hold the index as below (`false`: the next write is whole).
    known: bool,
    /// The files as read held something that couldn't be read (a record cut short or
    /// damaged, an index kept as JSON before): the next write is whole, so nothing is
    /// written after bytes no one can read past.
    unreadable: bool,
    items: BTreeMap<String, Entry>,
    trash: BTreeMap<String, Trashed>,
    replaced: BTreeMap<String, Replaced>,
    /// (Kept up to date part by part as sets' parts are written: never copied whole but
    /// when a whole set is written, or the whole index.)
    sets: BTreeMap<String, Set>,
    aliases: BTreeMap<String, String>,
    marks: BTreeMap<String, BTreeSet<String>>,
    meta: Value,
    gone: VecDeque<(Entry, u64)>,
    /// The journal's lines and bytes.
    lines: usize,
    bytes: u64,
    /// The next write's records joined into one where their kinds differ
    /// ([`Index::save_as_one`]).
    pub(super) together: bool,
}

impl Written {
    /// What the files hold once `ix` is written whole, with `sets` as its sets.
    pub(super) fn of(ix: &Index, sets: &Sets) -> Written {
        Written {
            known: true,
            items: ix.items.clone(),
            trash: ix.trash.clone(),
            replaced: ix.replaced.clone(),
            sets: (**sets).clone(),
            aliases: ix.aliases.clone(),
            marks: ix.marks.clone(),
            meta: ix.meta_json(),
            gone: ix.gone.clone(),
            lines: 0,
            bytes: 0,
            unreadable: false,
            together: false,
        }
    }

    /// The files as just read by [`Index::load`] (`ix.written`), taken as what they hold
    /// (a share followed): known unless something in them couldn't be read, their
    /// journal's real length kept (so it is folded in when long).
    pub(super) fn as_read(ix: &Index) -> Written {
        let mut w = ix.written.borrow().clone();
        w.known = !w.unreadable;
        w
    }
}

impl Written {
    /// Whether it says what the files hold (`false`: nothing read or written yet).
    pub(super) fn is_known(&self) -> bool {
        self.known
    }
    pub(super) fn items(&self) -> &BTreeMap<String, Entry> {
        &self.items
    }
    pub(super) fn trash(&self) -> &BTreeMap<String, Trashed> {
        &self.trash
    }
    pub(super) fn replaced(&self) -> &BTreeMap<String, Replaced> {
        &self.replaced
    }
    pub(super) fn aliases(&self) -> &BTreeMap<String, String> {
        &self.aliases
    }
    pub(super) fn marks(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.marks
    }
}

fn journal_path(ix: &Index) -> PathBuf {
    ix.dir.join(META_DIR).join(JOURNAL_FILE)
}

/// Lines for what of `now` differs from `was` (`was` brought up to `now`; what it had
/// before for each key changed added to `undo`).
fn diff<V: Clone + PartialEq>(
    now: &BTreeMap<String, V>,
    was: &mut BTreeMap<String, V>,
    put: impl Fn(&V) -> Value,
    gone: impl Fn(&str) -> Value,
    out: &mut Vec<Value>,
    undo: &mut Vec<(String, Option<V>)>,
) {
    for (k, v) in now {
        if was.get(k) != Some(v) {
            out.push(put(v));
            undo.push((k.clone(), was.insert(k.clone(), v.clone())));
        }
    }
    let left: Vec<String> = was
        .keys()
        .filter(|k| !now.contains_key(*k))
        .cloned()
        .collect();
    for k in left {
        out.push(gone(&k));
        let had = was.remove(&k);
        undo.push((k, had));
    }
}

/// `was` given back what it had before [`diff`] (its `undo`).
fn put_back<V>(was: &mut BTreeMap<String, V>, undo: Vec<(String, Option<V>)>) {
    for (k, had) in undo.into_iter().rev() {
        match had {
            Some(v) => {
                was.insert(k, v);
            }
            None => {
                was.remove(&k);
            }
        }
    }
}

/// What a write changed in [`Written`] beside the sets, put back when the write fails.
#[derive(Default)]
struct Undo {
    items: Vec<(String, Option<Entry>)>,
    trash: Vec<(String, Option<Trashed>)>,
    replaced: Vec<(String, Option<Replaced>)>,
    aliases: Option<BTreeMap<String, String>>,
    marks: Option<BTreeMap<String, BTreeSet<String>>>,
    meta: Option<Value>,
    gone: Option<VecDeque<(Entry, u64)>>,
}

impl Undo {
    fn put_back(self, w: &mut Written) {
        put_back(&mut w.items, self.items);
        put_back(&mut w.trash, self.trash);
        put_back(&mut w.replaced, self.replaced);
        if let Some(a) = self.aliases {
            w.aliases = a;
        }
        if let Some(m) = self.marks {
            w.marks = m;
        }
        if let Some(m) = self.meta {
            w.meta = m;
        }
        if let Some(g) = self.gone {
            w.gone = g;
        }
    }
}

/// The head of set `s` as its parts' record holds it: all of it but its media items,
/// entries, folders and layout lists (with their times).
fn head_json(s: &Set) -> Value {
    let mut v = json!({"name": s.name, "parent": s.parent, "holder": s.holder,
        "children": s.children, "rights": s.rights.as_ref().map(Rights::to_json),
        "rev": s.rev, "layout_at": s.layout_at});
    if let Some(b) = &s.layout_by {
        v["layout_by"] = b.clone();
    }
    v
}

/// Whether sets `a` and `b` have the same head ([`head_json`]).
fn same_head(a: &Set, b: &Set) -> bool {
    a.name == b.name
        && a.parent == b.parent
        && a.holder == b.holder
        && a.children == b.children
        && a.rights == b.rights
        && a.rev == b.rev
        && a.layout_at == b.layout_at
        && a.layout_by == b.layout_by
}

/// Set `to` given `from`'s head.
fn copy_head(to: &mut Set, from: &Set) {
    to.name.clone_from(&from.name);
    to.parent.clone_from(&from.parent);
    to.holder.clone_from(&from.holder);
    to.children.clone_from(&from.children);
    to.rights.clone_from(&from.rights);
    to.rev = from.rev;
    to.layout_at = from.layout_at;
    to.layout_by.clone_from(&from.layout_by);
}

/// Set `s` given the head `v` holds ([`head_json`]; read as [`Set::from_json`] reads it).
fn take_head(s: &mut Set, v: &Value) {
    s.name = v["name"].as_str().unwrap_or("").to_owned();
    s.parent = v["parent"]
        .as_str()
        .filter(|i| super::is_id(i))
        .map(str::to_owned);
    s.holder = v["holder"].as_str().map(str::to_owned);
    s.children = super::ids_of(&v["children"]);
    s.rights = Rights::from_json(&v["rights"]);
    s.rev = v["rev"].as_u64().unwrap_or(0);
    s.layout_at = v["layout_at"].as_u64().unwrap_or(0);
    s.layout_by = v.get("layout_by").filter(|b| b.is_object()).cloned();
}

/// Whether sets `a` and `b` have the same layout list `key`: the same ids, the same time
/// for its order and for each id.
fn same_list(a: &Set, b: &Set, key: &str) -> bool {
    let list = a.layout.get(key);
    list == b.layout.get(key)
        && a.ordered.get(key) == b.ordered.get(key)
        && list
            .into_iter()
            .flatten()
            .all(|id| a.placed.get(id) == b.placed.get(id))
}

/// Layout list `key` of set `s` (one it has) as its parts' record holds it: `[key, ids,
/// ordered, [placed]]`, a time not known `null`.
fn list_json(s: &Set, key: &str, ids: &[String]) -> Value {
    let placed: Vec<Option<&u64>> = ids.iter().map(|i| s.placed.get(i)).collect();
    json!([key, ids, s.ordered.get(key), placed])
}

/// Whether sets `a` and `b` hold the same as their files would: their parts, and of their
/// times those of things and lists in their layout (any others are dropped when a set is
/// settled).
fn same(a: &Set, b: &Set) -> bool {
    same_head(a, b)
        && a.items == b.items
        && a.entries == b.entries
        && a.folders == b.folders
        && a.layout.len() == b.layout.len()
        && a.layout.keys().all(|k| same_list(a, b, k))
}

/// The keys of the things of `now` and `was` that differ, of those `only` names (`None`:
/// all of either).
fn changed<V: PartialEq>(
    now: &BTreeMap<String, V>,
    was: &BTreeMap<String, V>,
    only: Option<&BTreeSet<String>>,
) -> Vec<String> {
    match only {
        Some(ids) => ids
            .iter()
            .filter(|id| now.get(*id) != was.get(*id))
            .cloned()
            .collect(),
        None => now
            .iter()
            .filter(|(k, v)| was.get(*k) != Some(*v))
            .map(|(k, _)| k.clone())
            .chain(was.keys().filter(|k| !now.contains_key(*k)).cloned())
            .collect(),
    }
}

/// A set changed whole in more than half of more than this many parts is written whole.
const WHOLE_PARTS: usize = 32;

/// What of set `now` differs from `was` (as written; brought up to it), of the parts `t`
/// names (every part when it says whole), as one record `{"set_parts": {"id", "head"?,
/// "items"?, "entries"?, "entries_gone"?, "folders"?, "folders_gone"?, "lists"?,
/// "lists_gone"?}}` (each part the whole state of what it names); `None` when nothing
/// differs. One changed whole in more than half its parts: `{"set"}`, whole.
fn set_parts(now: &Set, was: &mut Set, t: &Touch) -> Option<Value> {
    let old: &Set = was;
    let entries = changed(&now.entries, &old.entries, (!t.whole).then_some(&t.entries));
    let folders = changed(&now.folders, &old.folders, (!t.whole).then_some(&t.folders));
    let lists: Vec<String> = if t.whole {
        now.layout
            .keys()
            .chain(old.layout.keys().filter(|k| !now.layout.contains_key(*k)))
            .filter(|k| !same_list(now, old, k))
            .cloned()
            .collect()
    } else {
        t.lists
            .iter()
            .filter(|k| !same_list(now, old, k))
            .cloned()
            .collect()
    };
    let head = !same_head(now, old);
    let items = now.items != old.items;
    let parts = entries.len() + folders.len() + lists.len();
    if !head && !items && parts == 0 {
        return None;
    }
    let all = now.entries.len() + now.folders.len() + now.layout.len();
    if t.whole && parts > WHOLE_PARTS && parts * 2 > all {
        *was = now.clone();
        return Some(json!({ "set": now.to_json() }));
    }
    let mut p = serde_json::Map::new();
    p.insert("id".into(), json!(now.id));
    if head {
        p.insert("head".into(), head_json(now));
        copy_head(was, now);
    }
    if items {
        p.insert("items".into(), json!(now.items));
        was.items.clone_from(&now.items);
    }
    let (mut put, mut gone) = (Vec::new(), Vec::new());
    for id in entries {
        match now.entries.get(&id) {
            Some(e) => {
                put.push(e.to_json());
                was.entries.insert(id, e.clone());
            }
            None => {
                was.entries.remove(&id);
                gone.push(json!(id));
            }
        }
    }
    for (k, v) in [("entries", put), ("entries_gone", gone)] {
        if !v.is_empty() {
            p.insert(k.into(), Value::Array(v));
        }
    }
    let (mut put, mut gone) = (Vec::new(), Vec::new());
    for id in folders {
        match now.folders.get(&id) {
            Some(f) => {
                put.push(f.to_json());
                was.folders.insert(id, f.clone());
            }
            None => {
                was.folders.remove(&id);
                gone.push(json!(id));
            }
        }
    }
    for (k, v) in [("folders", put), ("folders_gone", gone)] {
        if !v.is_empty() {
            p.insert(k.into(), Value::Array(v));
        }
    }
    let (mut put, mut gone) = (Vec::new(), Vec::new());
    for k in lists {
        // (The times of the ids it held and holds now as they are now: those gone from
        // it are in another list written with it, or gone from the set.)
        let had = was.layout.remove(&k).unwrap_or_default();
        match now.layout.get(&k) {
            Some(l) => {
                put.push(list_json(now, &k, l));
                match now.ordered.get(&k) {
                    Some(at) => was.ordered.insert(k.clone(), *at),
                    None => was.ordered.remove(&k),
                };
                for id in l.iter().chain(&had) {
                    match now.placed.get(id) {
                        Some(at) => was.placed.insert(id.clone(), *at),
                        None => was.placed.remove(id),
                    };
                }
                was.layout.insert(k, l.clone());
            }
            None => {
                was.ordered.remove(&k);
                for id in &had {
                    match now.placed.get(id) {
                        Some(at) => was.placed.insert(id.clone(), *at),
                        None => was.placed.remove(id),
                    };
                }
                gone.push(json!(k));
            }
        }
    }
    for (k, v) in [("lists", put), ("lists_gone", gone)] {
        if !v.is_empty() {
            p.insert(k.into(), Value::Array(v));
        }
    }
    Some(json!({ "set_parts": p }))
}

/// The records for the sets `touched` names ([`Sets`]), `was` (as written) brought up to
/// `now`: a set new to the files whole, one gone as gone, one changed as its parts that
/// differ ([`set_parts`]).
fn diff_sets(
    now: &Sets,
    was: &mut BTreeMap<String, Set>,
    touched: BTreeMap<String, Touch>,
    out: &mut Vec<Value>,
) {
    for (id, t) in touched {
        let Some(s) = now.get(&id) else {
            if was.remove(&id).is_some() {
                out.push(json!({ "set_gone": id }));
            }
            continue;
        };
        match was.get_mut(&id) {
            Some(w) => {
                out.extend(set_parts(s, w, &t));
                // (A change that noted less than it changed would be lost: caught here in
                // the tests.)
                debug_assert!(
                    t.whole || same(s, w),
                    "set {id}: changed in a part its change didn't note"
                );
            }
            None => {
                out.push(json!({ "set": s.to_json() }));
                was.insert(id, s.clone());
            }
        }
    }
}

/// Writes `ix` (with `sets` as its sets): its changes as journal lines, or (`whole`, or
/// the journal long, or nothing known of the files) the whole snapshot with the journal
/// removed.
pub(super) fn save(ix: &Index, sets: &Sets, whole: bool) -> io::Result<()> {
    let mut w = ix.written.borrow_mut();
    let together = std::mem::take(&mut w.together);
    std::fs::create_dir_all(ix.dir.join(META_DIR))?;
    // (What changed in the sets since the last write: what this one looks at. Taken, so
    // a write that fails from here on leaves the files unknown: the next one is whole.)
    let touched = sets.take_touched();
    if whole || !w.known || w.lines >= FOLD_LINES || w.bytes >= FOLD_BYTES {
        w.known = false;
        idn_common::fsutil::write_private(&ix.file(), &snapshot_bytes(&ix.snapshot_with(sets)))?;
        // (Its records are all in the snapshot now; so is a JSON index brought over, kept
        // beside once as it was.)
        for gone in [
            journal_path(ix),
            ix.dir.join(META_DIR).join(OLD_JOURNAL_FILE),
        ] {
            match std::fs::remove_file(gone) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        let old = ix.old_file();
        if old.is_file() {
            std::fs::rename(&old, old.with_extension("json.old"))?;
        }
        *w = Written::of(ix, sets);
        return Ok(());
    }
    let mut undo = Undo::default();
    let mut out: Vec<Value> = Vec::new();
    diff(
        &ix.items,
        &mut w.items,
        |e| json!({ "item": e.to_json() }),
        |id| json!({ "item_gone": id }),
        &mut out,
        &mut undo.items,
    );
    diff(
        &ix.trash,
        &mut w.trash,
        |t| json!({ "trash": t.to_json() }),
        |id| json!({ "trash_gone": id }),
        &mut out,
        &mut undo.trash,
    );
    diff(
        &ix.replaced,
        &mut w.replaced,
        |r| json!({ "replaced": r.to_json() }),
        |id| json!({ "replaced_gone": id }),
        &mut out,
        &mut undo.replaced,
    );
    diff_sets(sets, &mut w.sets, touched, &mut out);
    // (An alias's line names it: the map's values alone don't.)
    let named: BTreeMap<String, (String, String)> = ix
        .aliases
        .iter()
        .map(|(f, t)| (f.clone(), (f.clone(), t.clone())))
        .collect();
    let mut was_named: BTreeMap<String, (String, String)> = w
        .aliases
        .iter()
        .map(|(f, t)| (f.clone(), (f.clone(), t.clone())))
        .collect();
    diff(
        &named,
        &mut was_named,
        |(f, t)| json!({ "alias": [f, t] }),
        |f| json!({ "alias_gone": f }),
        &mut out,
        &mut Vec::new(),
    );
    undo.aliases = Some(std::mem::replace(&mut w.aliases, ix.aliases.clone()));
    // (A holder's marks as what was added and taken away, when that is shorter than all
    // of them: a program marking one item writes that one, not its thousands.)
    for (h, now) in &ix.marks {
        let Some(was) = w.marks.get(h) else {
            out.push(json!({ "marks": [h, now] }));
            continue;
        };
        if was == now {
            continue;
        }
        let add: Vec<&String> = now.difference(was).collect();
        let take: Vec<&String> = was.difference(now).collect();
        if add.len() + take.len() >= now.len() {
            out.push(json!({ "marks": [h, now] }));
            continue;
        }
        if !add.is_empty() {
            out.push(json!({ "marks_add": [h, add] }));
        }
        if !take.is_empty() {
            out.push(json!({ "marks_remove": [h, take] }));
        }
    }
    for h in w.marks.keys().filter(|h| !ix.marks.contains_key(*h)) {
        out.push(json!({ "marks_gone": h }));
    }
    undo.marks = Some(std::mem::replace(&mut w.marks, ix.marks.clone()));
    // (Only the feed's place moved, as with most changes: that alone, not every setting.)
    let meta = ix.meta_json();
    if meta != w.meta {
        let but_seq = |m: &Value| {
            let mut m = m.clone();
            if let Some(o) = m.as_object_mut() {
                o.remove("seq");
            }
            m
        };
        if but_seq(&meta) == but_seq(&w.meta) {
            // (In the change's own record when there is one: one record a change.)
            match out.last_mut().and_then(Value::as_object_mut) {
                Some(last) if !last.contains_key("seq") => {
                    last.insert("seq".into(), json!(ix.seq));
                }
                _ => out.push(json!({ "seq": ix.seq })),
            }
        } else {
            out.push(json!({ "meta": meta }));
        }
        undo.meta = Some(std::mem::replace(&mut w.meta, meta));
    }
    if ix.gone != w.gone {
        out.push(json!({ "gone": ix.gone_json() }));
        undo.gone = Some(std::mem::replace(&mut w.gone, ix.gone.clone()));
    }
    if out.is_empty() {
        return Ok(());
    }
    // (One record of them all when no two are of the same kind: each holds a whole state,
    // so the order they are taken in doesn't matter.)
    if together && out.len() > 1 {
        let mut one = serde_json::Map::new();
        let mut clash = false;
        for (k, x) in out.iter().filter_map(Value::as_object).flatten() {
            clash |= one.insert(k.clone(), x.clone()).is_some();
        }
        if !clash {
            out = vec![Value::Object(one)];
        }
    }
    let path = journal_path(ix);
    let mut text = Vec::new();
    // (A journal left empty by a power cut is begun again too.)
    if std::fs::metadata(&path).map_or(true, |m| m.len() == 0) {
        text.extend_from_slice(JOURNAL_MAGIC);
    }
    for v in &out {
        text.extend_from_slice(&frame(v));
    }
    let wrote = append(&path, &text);
    if wrote.is_err() {
        // (What the files hold is unknown now: the next write is whole. What they held
        // before is kept: a share read again meanwhile isn't taken as having this. The
        // sets' copies aren't put back: nothing reads them before that whole write.)
        undo.put_back(&mut w);
        w.known = false;
    }
    wrote?;
    w.lines += out.len();
    w.bytes += text.len() as u64;
    Ok(())
}

/// How many lines `ix`'s journal holds.
pub(super) fn lines(ix: &Index) -> usize {
    ix.written.borrow().lines
}

/// `bytes` added at the end of the journal at `path` (made, private, if missing), on the
/// disk before this returns.
fn append(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    let mut f = o.open(path)?;
    f.write_all(bytes)?;
    f.sync_data()
}

/// The journal taken into `ix`, just read from its snapshot (`old`: a JSON index, whose
/// JSON-lines journal is read instead). Its next write is whole when there was any
/// journal (folded in), and always for a JSON index (written in this form).
pub(super) fn replay(ix: &mut Index, old: bool) -> io::Result<()> {
    let path = if old {
        ix.dir.join(META_DIR).join(OLD_JOURNAL_FILE)
    } else {
        journal_path(ix)
    };
    let b = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
        }
    };
    let mut lines = 0;
    // (The sets whose parts were read: settled once at the end.)
    let mut parted = BTreeSet::new();
    let unreadable = std::cell::Cell::new(false);
    let stopped = |what: String| {
        // (The last record cut short by a stop mid-write; anything after it isn't trusted
        // either. The next write is whole: nothing is added after bytes no one can read
        // past.)
        unreadable.set(true);
        idn_open_protocol::log::log(&format!(
            "library: {}: {what} not read (and none after it)",
            path.display()
        ));
    };
    if old {
        for (n, line) in b.split(|c| *c == b'\n').enumerate() {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let taken = serde_json::from_slice::<Value>(line)
                .ok()
                .is_some_and(|v| take_line(ix, &v, &mut parted));
            if !taken {
                stopped(format!("line {}", n + 1));
                break;
            }
            lines += 1;
        }
    } else if path.is_file() {
        match b.strip_prefix(JOURNAL_MAGIC.as_slice()) {
            None => stopped("the start".into()),
            Some(rest) => {
                let (vs, end) = unframe(rest, 0);
                for v in &vs {
                    if !take_line(ix, v, &mut parted) {
                        stopped(format!("record {}", lines + 1));
                        break;
                    }
                    lines += 1;
                }
                if end < rest.len() && lines == vs.len() {
                    stopped(format!("record {}", lines + 1));
                }
            }
        }
    }
    for id in &parted {
        if let Some(s) = ix.sets.get_mut(id) {
            s.settle();
        }
    }
    ix.sets.loaded();
    let mut w = Written::of(ix, &ix.sets);
    w.unreadable = old || unreadable.get();
    if !old {
        w.lines = lines;
        w.bytes = b.len() as u64;
    }
    // (Folded into the snapshot at the next write.)
    w.known = !w.unreadable && lines == 0 && ix.file().is_file();
    *ix.written.borrow_mut() = w;
    Ok(())
}

/// One journal line (record) taken into `ix`: whether it was one. A record holds one
/// change, with the feed's place beside it (`seq`) when that moved too. The sets whose
/// parts it holds are added to `parted` (to be settled once all are read).
fn take_line(ix: &mut Index, v: &Value, parted: &mut BTreeSet<String>) -> bool {
    let Some(o) = v.as_object().filter(|o| !o.is_empty()) else {
        return false;
    };
    o.iter().all(|(op, x)| take_op(ix, op, x, parted))
}

/// The parts of a set a `set_parts` record holds ([`set_parts`]) taken into set `s`, each
/// read as [`Set::from_json`] reads the same in a whole set. (The times of ids no longer
/// in any list are dropped when it is settled.)
fn take_parts(s: &mut Set, v: &Value) {
    fn list<'a>(v: &'a Value, k: &str) -> &'a [Value] {
        v[k].as_array().map_or(&[][..], Vec::as_slice)
    }
    if v["head"].is_object() {
        take_head(s, &v["head"]);
    }
    if v.get("items").is_some() {
        s.items = super::ids_of(&v["items"]);
    }
    for e in list(v, "entries").iter().filter_map(SetEntry::from_json) {
        s.entries.insert(e.id.clone(), e);
    }
    for id in super::strings(&v["entries_gone"]) {
        s.entries.remove(&id);
    }
    for f in list(v, "folders").iter().filter_map(SetFolder::from_json) {
        s.folders.insert(f.id.clone(), f);
    }
    for id in super::strings(&v["folders_gone"]) {
        s.folders.remove(&id);
    }
    for l in list(v, "lists") {
        let Some(key) = l[0].as_str().filter(|k| k.is_empty() || super::is_id(k)) else {
            continue;
        };
        let placed = l[3].as_array();
        let mut ids = Vec::new();
        for (n, id) in l[1].as_array().into_iter().flatten().enumerate() {
            let Some(id) = id.as_str().filter(|i| super::is_id(i)) else {
                continue;
            };
            match placed.and_then(|p| p.get(n)).and_then(Value::as_u64) {
                Some(at) => s.placed.insert(id.to_owned(), at),
                None => s.placed.remove(id),
            };
            ids.push(id.to_owned());
        }
        match l[2].as_u64() {
            Some(at) => s.ordered.insert(key.to_owned(), at),
            None => s.ordered.remove(key),
        };
        s.layout.insert(key.to_owned(), ids);
    }
    for key in super::strings(&v["lists_gone"]) {
        s.layout.remove(&key);
        s.ordered.remove(&key);
    }
}

/// One change of a record taken into `ix`: whether it was one.
fn take_op(ix: &mut Index, op: &str, x: &Value, parted: &mut BTreeSet<String>) -> bool {
    let s = |x: &Value| x.as_str().map(str::to_owned);
    match op {
        "item" => match Entry::from_json(x) {
            Some(e) => ix.put(e),
            None => return false,
        },
        "item_gone" => {
            let Some(id) = s(x) else { return false };
            ix.take(&id);
        }
        "trash" => match Trashed::from_json(x) {
            Some(t) => {
                ix.trash.insert(t.entry.id.clone(), t);
            }
            None => return false,
        },
        "trash_gone" => {
            let Some(id) = s(x) else { return false };
            ix.trash.remove(&id);
        }
        "replaced" => match Replaced::from_json(x) {
            Some(r) => {
                ix.replaced.insert(r.id.clone(), r);
            }
            None => return false,
        },
        "replaced_gone" => {
            let Some(id) = s(x) else { return false };
            ix.replaced.remove(&id);
        }
        "set" => match Set::from_json(x) {
            Some(st) => {
                ix.sets.insert(st.id.clone(), st);
            }
            None => return false,
        },
        "set_gone" => {
            let Some(id) = s(x) else { return false };
            ix.sets.remove(&id);
        }
        "set_parts" => {
            let Some(id) = s(&x["id"]).filter(|i| super::is_id(i)) else {
                return false;
            };
            // (No such set: one gone later in the journal, read over a snapshot written
            // after it went.)
            if let Some(st) = ix.sets.get_mut(&id) {
                take_parts(st, x);
                parted.insert(id);
            }
        }
        "alias" => {
            let (Some(from), Some(to)) = (s(&x[0]), s(&x[1])) else {
                return false;
            };
            if !super::is_id(&from) || !super::is_id(&to) {
                return false;
            }
            // (As written: the line says where it points, its followers have their own.)
            ix.remove_alias(&from);
            ix.alias_of
                .entry(to.clone())
                .or_default()
                .insert(from.clone());
            ix.aliases.insert(from, to);
        }
        "alias_gone" => {
            let Some(from) = s(x) else { return false };
            ix.remove_alias(&from);
        }
        "marks" => {
            let Some(h) = s(&x[0]) else { return false };
            ix.marks
                .insert(h, super::strings(&x[1]).into_iter().collect());
        }
        "marks_add" | "marks_remove" => {
            let Some(h) = s(&x[0]) else { return false };
            let ids = super::strings(&x[1]);
            let m = ix.marks.entry(h).or_default();
            for id in ids {
                if op == "marks_add" {
                    m.insert(id);
                } else {
                    m.remove(&id);
                }
            }
        }
        "marks_gone" => {
            let Some(h) = s(x) else { return false };
            ix.marks.remove(&h);
        }
        "meta" => ix.take_meta(x),
        "seq" => {
            let Some(n) = x.as_u64() else { return false };
            ix.seq = n;
        }
        "gone" => ix.take_gone(x),
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "idn-libjournal-{tag}-{}-{}",
            std::process::id(),
            idn_common::hex::hex(&idn_open_protocol::random::secure_random::<4>())
        ));
        std::fs::create_dir_all(d.join(META_DIR)).unwrap();
        d
    }

    fn entry(id: &str, path: &str) -> Entry {
        Entry::new(id.into(), path.into(), 10, 20)
    }

    /// The journal's records as JSON.
    fn records(ix: &Index) -> Vec<Value> {
        let b = std::fs::read(journal_path(ix)).unwrap();
        let rest = b.strip_prefix(JOURNAL_MAGIC.as_slice()).unwrap();
        let (vs, end) = unframe(rest, 0);
        assert_eq!(end, rest.len());
        vs
    }

    #[test]
    fn changes_go_to_the_journal_and_come_back() {
        let d = dir("back");
        let mut ix = Index::load(&d).unwrap();
        ix.put(entry("00000000000000a1", "x.mp4"));
        ix.save().unwrap();
        // (The first write is whole.)
        assert!(!journal_path(&ix).exists());
        ix.put(entry("00000000000000b2", "y.mp4"));
        ix.take("00000000000000a1");
        ix.put_alias("00000000000000a1", "00000000000000b2");
        ix.sets.insert(
            "5e70000000000001".into(),
            Set {
                id: "5e70000000000001".into(),
                name: "Sunday".into(),
                items: vec!["00000000000000b2".into()],
                ..Default::default()
            },
        );
        ix.top_sets.push("5e70000000000001".into());
        ix.marks
            .insert("h".into(), ["00000000000000b2".to_owned()].into());
        ix.seq = 7;
        ix.save().unwrap();
        assert_eq!(records(&ix).len(), 6, "{:?}", records(&ix));
        // Nothing more changed: nothing written.
        ix.save().unwrap();
        assert_eq!(records(&ix).len(), 6);
        // One item changed and the feed's place moved with it: one record, the item and
        // the place, not every setting again.
        let mut e = ix.items["00000000000000b2"].clone();
        e.title = "T".into();
        ix.put(e);
        ix.seq = 8;
        ix.save().unwrap();
        let r = records(&ix);
        assert_eq!(r.len(), 7, "{r:?}");
        assert_eq!(r[6]["item"]["title"], "T");
        assert_eq!(r[6]["seq"], 8);
        assert_eq!(Index::load(&d).unwrap().seq, 8);
        let back = Index::load(&d).unwrap();
        assert!(
            back.get("00000000000000b2").is_some() && !back.items.contains_key("00000000000000a1")
        );
        assert_eq!(
            back.get("00000000000000a1").map(|e| e.id.as_str()),
            Some("00000000000000b2")
        );
        assert_eq!(
            back.aliases_of("00000000000000b2"),
            vec!["00000000000000a1".to_owned()]
        );
        assert_eq!(back.sets["5e70000000000001"].name, "Sunday");
        assert_eq!(back.top_sets, vec!["5e70000000000001".to_owned()]);
        assert_eq!(back.holders("00000000000000a1"), vec!["h".to_owned()]);
        assert_eq!(back.seq, 8);
        assert_eq!(back.items["00000000000000b2"].title, "T");
        // Read with a journal: folded at the next write.
        back.save().unwrap();
        assert!(!journal_path(&back).exists());
        let again = Index::load(&d).unwrap();
        assert_eq!(again.items, back.items);
        assert_eq!(again.sets, back.sets);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_last_line_cut_short_is_left_out() {
        let d = dir("cut");
        let mut ix = Index::load(&d).unwrap();
        ix.put(entry("00000000000000a1", "x.mp4"));
        ix.save().unwrap();
        ix.put(entry("00000000000000b2", "y.mp4"));
        ix.save().unwrap();
        let p = journal_path(&ix);
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        let whole = frame(&json!({"item": {"id": "00000000000000c3", "path": "z.mp4"}}));
        f.write_all(&whole[..whole.len() - 3]).unwrap();
        drop(f);
        let mut back = Index::load(&d).unwrap();
        assert!(back.get("00000000000000b2").is_some());
        assert!(back.get("00000000000000c3").is_none());
        // The next change isn't written after the bytes no one can read past: it is read
        // back.
        back.put(entry("00000000000000d4", "w.mp4"));
        back.save().unwrap();
        let again = Index::load(&d).unwrap();
        assert!(again.get("00000000000000d4").is_some() && again.get("00000000000000b2").is_some());
        // Nor after a journal a power cut left empty.
        std::fs::write(journal_path(&again), b"").unwrap();
        let mut back = Index::load(&d).unwrap();
        back.put(entry("00000000000000e5", "v.mp4"));
        back.save().unwrap();
        assert!(Index::load(&d).unwrap().get("00000000000000e5").is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A record whose bytes changed (its CRC-32 no longer theirs) is left out, and so is
    /// everything after it.
    #[test]
    fn a_damaged_record_and_those_after_it_are_left_out() {
        let d = dir("damaged");
        let mut ix = Index::load(&d).unwrap();
        ix.put(entry("00000000000000a1", "x.mp4"));
        ix.save().unwrap();
        ix.put(entry("00000000000000b2", "y.mp4"));
        ix.save().unwrap();
        let b2_ends = std::fs::metadata(journal_path(&ix)).unwrap().len() as usize;
        ix.put(entry("00000000000000c3", "z.mp4"));
        ix.save().unwrap();
        ix.put(entry("00000000000000d4", "w.mp4"));
        ix.save().unwrap();
        let mut b = std::fs::read(journal_path(&ix)).unwrap();
        b[b2_ends + 12] ^= 0xff;
        std::fs::write(journal_path(&ix), b).unwrap();
        let back = Index::load(&d).unwrap();
        assert!(back.get("00000000000000b2").is_some());
        assert!(back.get("00000000000000c3").is_none() && back.get("00000000000000d4").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A holder's marks: what was added or taken away, not all of them each time.
    #[test]
    fn marks_are_written_as_what_changed() {
        let d = dir("marks");
        let mut ix = Index::load(&d).unwrap();
        let ids: Vec<String> = (0..50).map(|i| format!("{i:016x}")).collect();
        for id in &ids {
            ix.put(entry(id, &format!("{id}.mp4")));
        }
        ix.marks
            .insert("show-app".into(), ids[..40].iter().cloned().collect());
        ix.save().unwrap();
        ix.marks
            .get_mut("show-app")
            .unwrap()
            .insert(ids[45].clone());
        ix.save().unwrap();
        ix.marks.get_mut("show-app").unwrap().remove(&ids[0]);
        ix.marks.insert("other".into(), [ids[1].clone()].into());
        ix.save().unwrap();
        let r = records(&ix);
        assert!(
            r.contains(&json!({"marks_add": ["show-app", [ids[45]]]})),
            "{r:?}"
        );
        assert!(
            r.contains(&json!({"marks_remove": ["show-app", [ids[0]]]})),
            "{r:?}"
        );
        assert!(r.contains(&json!({"marks": ["other", [ids[1]]]})), "{r:?}");
        ix.marks.remove("other");
        ix.save().unwrap();
        assert_eq!(records(&ix).last(), Some(&json!({"marks_gone": "other"})));
        let back = Index::load(&d).unwrap();
        assert_eq!(back.marks, ix.marks);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn read_again_over_a_newer_snapshot_ends_the_same() {
        let d = dir("refold");
        let mut ix = Index::load(&d).unwrap();
        ix.put(entry("00000000000000a1", "x.mp4"));
        ix.save().unwrap();
        let mut e = entry("00000000000000a1", "x.mp4");
        e.title = "one".into();
        ix.put(e.clone());
        ix.save().unwrap();
        e.title = "two".into();
        ix.put(e);
        ix.take("00000000000000a1");
        ix.put(entry("00000000000000b2", "y.mp4"));
        ix.save().unwrap();
        // A fold cut after the snapshot, before the journal went.
        let j = std::fs::read(journal_path(&ix)).unwrap();
        ix.save_whole().unwrap();
        std::fs::write(journal_path(&ix), j).unwrap();
        let back = Index::load(&d).unwrap();
        assert_eq!(back.items, ix.items);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A set's entries, folders and layout go to the journal and the snapshot and come
    /// back as they were; a set kept before them (no such fields) comes back with its
    /// items its whole layout.
    #[test]
    fn a_sets_entries_folders_and_layout_come_back() {
        let d = dir("set-parts");
        let mut ix = Index::load(&d).unwrap();
        ix.put(entry("00000000000000a1", "x.mp4"));
        ix.put(entry("00000000000000b2", "y.pptx"));
        ix.save().unwrap();
        let (sid, e1, e2, f1) = (
            "5e70000000000001",
            "e000000000000001",
            "e000000000000002",
            "f000000000000001",
        );
        let mut s = Set {
            id: sid.into(),
            name: "Sunday".into(),
            items: vec!["00000000000000a1".into()],
            rev: 4,
            ..Default::default()
        };
        s.entries.insert(
            e1.into(),
            SetEntry {
                id: e1.into(),
                kind: "presentation".into(),
                name: "Welcome".into(),
                item: Some("00000000000000b2".into()),
                data: Some(json!({"slides": [1, 2, {"#1": "x"}], "deadbeefdeadbeef": null})),
                rev: 3,
                conflict_of: None,
                conflict_by: None,
                chosen_at: 1_765_000_000_200,
                changed: 1_765_000_000_100,
            },
        );
        s.entries.insert(
            e2.into(),
            SetEntry {
                id: e2.into(),
                kind: "playlist".into(),
                name: "Songs".into(),
                rev: 1,
                conflict_of: Some(e1.into()),
                conflict_by: Some("00000000000000c1".into()),
                ..Default::default()
            },
        );
        s.folders.insert(
            f1.into(),
            SetFolder {
                id: f1.into(),
                name: "Music".into(),
                parent: None,
                data: Some(json!({"colour": "blue"})),
                changed: 1_765_000_000_100,
            },
        );
        s.layout.insert(String::new(), vec![e1.into(), f1.into()]);
        s.layout
            .insert(f1.into(), vec!["00000000000000a1".into(), e2.into()]);
        s.layout_at = 1_765_000_000_123;
        s.layout_by = Some(json!({"holder": "show-app", "user": "ann"}));
        s.settle();
        ix.sets.insert(sid.into(), s.clone());
        ix.top_sets.push(sid.into());
        ix.save().unwrap();
        assert!(records(&ix).iter().any(|r| r["set"]["id"] == sid));
        let back = Index::load(&d).unwrap();
        assert_eq!(back.sets[sid], s);
        assert_eq!(back.sets[sid].folders[f1].parent, None);
        // Folded into the snapshot: the same.
        back.save_whole().unwrap();
        assert_eq!(Index::load(&d).unwrap().sets[sid], s);

        // A set as kept before entries and folders, in the journal.
        let old = "5e70000000000002";
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(journal_path(&ix))
            .or_else(|_| {
                std::fs::write(journal_path(&ix), JOURNAL_MAGIC)?;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(journal_path(&ix))
            })
            .unwrap();
        f.write_all(&frame(&json!({"set": {"id": old, "name": "Old",
            "items": ["00000000000000b2", "00000000000000a1"], "children": [], "rev": 2}})))
            .unwrap();
        drop(f);
        let back = Index::load(&d).unwrap();
        let o = &back.sets[old];
        assert_eq!(o.items, ["00000000000000b2", "00000000000000a1"]);
        assert!(o.entries.is_empty() && o.folders.is_empty());
        assert_eq!(o.layout, BTreeMap::from([(String::new(), o.items.clone())]));
        assert_eq!(o.layout_at, 0);
        // (Its things' times not kept then: the layout's.)
        assert_eq!(o.placed.len(), 2);
        assert!(o.placed.values().chain(o.ordered.values()).all(|t| *t == 0));
        assert_eq!(back.sets[sid], s);
        let _ = std::fs::remove_dir_all(&d);
    }

    const SID: &str = "5e70000000000001";
    const F1: &str = "f000000000000001";
    const F2: &str = "f000000000000002";

    /// Entry `i`'s id in [`set_of`].
    fn e(i: usize) -> String {
        format!("e{i:015x}")
    }

    /// A set of `n` entries (no media items) spread over two folders and its top,
    /// settled.
    fn set_of(sid: &str, n: usize) -> Set {
        let mut s = Set {
            id: sid.into(),
            name: "Sunday".into(),
            rev: 1,
            layout_at: 1_765_000_000_000,
            ..Default::default()
        };
        for f in [F1, F2] {
            s.folders.insert(
                f.into(),
                SetFolder {
                    id: f.into(),
                    name: "Folder".into(),
                    ..Default::default()
                },
            );
            s.layout.entry(String::new()).or_default().push(f.into());
        }
        let lists = [String::new(), F1.to_owned(), F2.to_owned()];
        for i in 0..n {
            s.entries.insert(
                e(i),
                SetEntry {
                    id: e(i),
                    kind: "presentation".into(),
                    name: format!("Entry {i}"),
                    data: Some(json!({ "slides": i })),
                    rev: 1,
                    ..Default::default()
                },
            );
            s.layout.entry(lists[i % 3].clone()).or_default().push(e(i));
        }
        s.settle();
        s
    }

    /// The journal's records of sets: `set`, `set_parts`, `set_gone`.
    fn set_records(ix: &Index) -> Vec<Value> {
        records(ix)
            .into_iter()
            .filter(|r| {
                ["set", "set_parts", "set_gone"]
                    .iter()
                    .any(|k| r.get(*k).is_some())
            })
            .collect()
    }

    /// Changes noted part by part are written as those parts only (one entry changed: that
    /// entry and the set's head), and read back as the set they were made to: from the
    /// journal, from the journal read twice, and over a newer snapshot.
    #[test]
    fn a_sets_parts_come_back_as_the_set_they_were_made_to() {
        let d = dir("parts");
        let mut ix = Index::load(&d).unwrap();
        ix.sets.insert(SID.into(), set_of(SID, 300));
        ix.top_sets.push(SID.into());
        ix.save().unwrap();
        {
            let (s, t) = ix.sets.edit(SID).unwrap();
            s.entries.get_mut(&e(3)).unwrap().name = "Renamed".into();
            s.rev += 1;
            t.entry(&e(3));
        }
        ix.save().unwrap();
        let r = set_records(&ix);
        assert_eq!(r.len(), 1, "{r:?}");
        let p = &r[0]["set_parts"];
        assert_eq!(p["entries"].as_array().map(Vec::len), Some(1));
        assert_eq!(p["entries"][0]["name"], "Renamed");
        assert_eq!(p["head"]["rev"], 2);
        assert!(p.get("lists").is_none() && p.get("items").is_none(), "{p}");
        assert!(frame(&r[0]).len() < 300, "{}", frame(&r[0]).len());

        // An entry deleted, a folder renamed, the top's order given.
        {
            let (s, t) = ix.sets.edit(SID).unwrap();
            let gone = e(7);
            let k = s.list_of(&gone).unwrap().to_owned();
            s.layout.get_mut(&k).unwrap().retain(|i| *i != gone);
            s.entries.remove(&gone);
            s.placed.remove(&gone);
            t.entry(&gone);
            t.list(&k);
            s.folders.get_mut(F1).unwrap().name = "Songs".into();
            s.set_folder_changed(F1, 1_765_000_000_500);
            t.folder(F1);
            s.layout.get_mut("").unwrap().reverse();
            s.set_ordered("", 1_765_000_000_600);
            t.list("");
            s.rev += 1;
        }
        ix.save().unwrap();
        // A folder deleted with what it holds.
        {
            let (s, t) = ix.sets.edit(SID).unwrap();
            for i in s.layout.remove(F2).unwrap() {
                s.entries.remove(&i);
                s.placed.remove(&i);
                t.entry(&i);
            }
            s.folders.remove(F2);
            s.ordered.remove(F2);
            s.placed.remove(F2);
            s.layout.get_mut("").unwrap().retain(|i| i != F2);
            t.folder(F2);
            t.list(F2);
            t.list("");
            s.rev += 1;
        }
        ix.save().unwrap();
        let r = set_records(&ix);
        assert_eq!(r.len(), 3, "{r:?}");
        assert!(r.iter().all(|r| r["set_parts"]["id"] == SID), "{r:?}");
        assert_eq!(r[2]["set_parts"]["folders_gone"], json!([F2]));
        assert_eq!(r[2]["set_parts"]["lists_gone"], json!([F2]));
        let want = ix.sets[SID].clone();
        // (Still settled, as every change leaves a set.)
        let mut settled = want.clone();
        settled.settle();
        assert_eq!(settled, want);
        assert_eq!(Index::load(&d).unwrap().sets[SID], want);

        // Read twice: the same.
        let j = std::fs::read(journal_path(&ix)).unwrap();
        let mut twice = j.clone();
        twice.extend_from_slice(&j[JOURNAL_MAGIC.len()..]);
        std::fs::write(journal_path(&ix), &twice).unwrap();
        assert_eq!(Index::load(&d).unwrap().sets[SID], want);
        // Over a newer snapshot (a fold cut before the journal went): the same.
        Index::load(&d).unwrap().save_whole().unwrap();
        assert!(!journal_path(&ix).exists());
        std::fs::write(journal_path(&ix), &j).unwrap();
        let back = Index::load(&d).unwrap();
        assert_eq!(back.sets[SID], want);
        assert!(back.sets == ix.sets);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A change through the set as a whole (nothing noted) is still written: the set is
    /// compared whole and what differs written; one changed in most of its parts is
    /// written whole, and parts after it read over it. A set taken away: said gone.
    #[test]
    fn a_change_that_notes_nothing_is_still_written() {
        let d = dir("unnoted");
        let mut ix = Index::load(&d).unwrap();
        ix.sets.insert(SID.into(), set_of(SID, 100));
        ix.save().unwrap();
        ix.sets
            .get_mut(SID)
            .unwrap()
            .entries
            .get_mut(&e(5))
            .unwrap()
            .name = "Changed".into();
        ix.save().unwrap();
        let r = set_records(&ix);
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(
            r[0]["set_parts"]["entries"].as_array().map(Vec::len),
            Some(1)
        );
        assert_eq!(r[0]["set_parts"]["entries"][0]["name"], "Changed");
        assert_eq!(Index::load(&d).unwrap().sets[SID], ix.sets[SID]);
        // Its head through `edit`, nothing noted: written.
        ix.sets.edit(SID).unwrap().0.name = "Easter".into();
        ix.save().unwrap();
        assert_eq!(set_records(&ix)[1]["set_parts"]["head"]["name"], "Easter");
        // Most of it changed: written whole.
        for en in ix.sets.get_mut(SID).unwrap().entries.values_mut() {
            en.rev += 1;
        }
        ix.save().unwrap();
        let r = set_records(&ix);
        assert_eq!(r.len(), 3, "{r:?}");
        assert_eq!(r[2]["set"]["id"], SID);
        {
            let (s, t) = ix.sets.edit(SID).unwrap();
            s.entries.get_mut(&e(9)).unwrap().name = "After".into();
            t.entry(&e(9));
        }
        ix.save().unwrap();
        assert_eq!(set_records(&ix)[3]["set_parts"]["id"], SID);
        assert!(Index::load(&d).unwrap().sets == ix.sets);
        ix.sets.remove(SID);
        ix.save().unwrap();
        assert_eq!(set_records(&ix).last(), Some(&json!({ "set_gone": SID })));
        assert!(Index::load(&d).unwrap().sets.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A journal cut short inside a set's parts' record: read up to the record before it.
    #[test]
    fn a_sets_parts_cut_short_are_left_out() {
        let d = dir("parts-cut");
        let mut ix = Index::load(&d).unwrap();
        ix.sets.insert(SID.into(), set_of(SID, 30));
        ix.save().unwrap();
        {
            let (s, t) = ix.sets.edit(SID).unwrap();
            s.entries.get_mut(&e(1)).unwrap().name = "One".into();
            s.rev += 1;
            t.entry(&e(1));
        }
        ix.save().unwrap();
        let kept = ix.sets[SID].clone();
        let len = std::fs::metadata(journal_path(&ix)).unwrap().len() as usize;
        {
            let (s, t) = ix.sets.edit(SID).unwrap();
            s.entries.get_mut(&e(2)).unwrap().name = "Two".into();
            s.rev += 1;
            t.entry(&e(2));
        }
        ix.save().unwrap();
        let b = std::fs::read(journal_path(&ix)).unwrap();
        assert!(b.len() > len + 16);
        std::fs::write(journal_path(&ix), &b[..len + (b.len() - len) / 2]).unwrap();
        let back = Index::load(&d).unwrap();
        assert_eq!(back.sets[SID], kept);
        assert_eq!(back.sets[SID].entries[&e(2)].name, "Entry 2");
        let _ = std::fs::remove_dir_all(&d);
    }
}
