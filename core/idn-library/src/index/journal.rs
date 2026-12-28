//! The index's files: a snapshot ([`super::INDEX_FILE`]) and a journal of what changed
//! since ([`JOURNAL_FILE`]), each record the whole state then of one item, set, alias,
//! holder's marks or setting (or that it went), or a holder's marks added or taken away,
//! or the parts of one set that changed ([`set_parts`]), or what of the items kept aside
//! changed ([`gone_part`]). The journal is read after the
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
//! The items kept aside (gone, or expected back from a copy) are one list, in the order they
//! were put there. Of a long one what changed is written: those that left it, and those put
//! at its end. An item named there is taken out of the list wherever it is and, if put, added
//! at its end, so read again over a newer snapshot the list ends the same too: an item named
//! is where its last record put it, any other as the snapshot has it. (A restore of a large
//! library wrote the whole list of what it still expected at every look at the folder.)
//!
//! What was written is kept beside the index ([`Written`]): a write compares the index
//! with it and writes only what differs. (Not an embedded database: those aren't safe on
//! a network share, where a library may live.)
//!
//! What the library's own files looked like when last read or written is kept too
//! ([`FilesSeen`]): a write looks at them first, and writes nothing when they are others now,
//! or gone (a disk mounted over the library's folder since, or taken away). (An index begun
//! in an empty folder was written over the real one once its disk came.)

use super::{
    Entry, Index, META_DIR, Replaced, Rights, Set, SetEntry, SetFolder, Sets, Touch, Trashed,
    Unneeded,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
/// …or this many bytes; of a large library, once it is half as long as the snapshot, and as
/// many more records with it ([`Written::long`]).
const FOLD_BYTES: u64 = 2 * 1024 * 1024;
/// A record longer than this is damage, not a record.
const MAX_RECORD: usize = 1 << 30;
/// How long after a fold that failed (a full disk) the next one is tried.
const FOLD_AGAIN: Duration = Duration::from_secs(60);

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

/// The bytes a snapshot's and a journal's file start with: their own 8, then the length and
/// CRC-32 of the first record.
const HEADER: usize = 16;

/// What an index's files look like: the snapshot, the journal, and both as JSON (`None`: no
/// such file), each by its length and its first [`HEADER`] bytes, which say what a snapshot
/// holds. (Not by their times: some disks round these, or set them later.)
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct FilesSeen([Option<(u64, Vec<u8>)>; 4]);

impl FilesSeen {
    /// Those of the library at `dir` now; an error when one can't be looked at.
    pub(super) fn now(dir: &Path) -> io::Result<FilesSeen> {
        let look = |name: &str| -> io::Result<Option<(u64, Vec<u8>)>> {
            let path = dir.join(META_DIR).join(name);
            let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
            let f = match std::fs::File::open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(named(e)),
            };
            let len = f.metadata().map_err(named)?.len();
            let mut start = Vec::with_capacity(HEADER);
            f.take(HEADER as u64)
                .read_to_end(&mut start)
                .map_err(named)?;
            Ok(Some((len, start)))
        };
        Ok(FilesSeen([
            look(super::INDEX_FILE)?,
            look(JOURNAL_FILE)?,
            look(super::OLD_INDEX_FILE)?,
            look(OLD_JOURNAL_FILE)?,
        ]))
    }

    /// Whether there is an index (a snapshot, in either form).
    fn any(&self) -> bool {
        self.0[0].is_some() || self.0[2].is_some()
    }

    /// The library's folder, its files looking so when last seen, as it is with them `now`.
    fn folder(&self, now: &FilesSeen) -> FolderNow {
        if self == now {
            FolderNow::Same
        } else if self.any() && !now.any() {
            FolderNow::Gone
        } else {
            FolderNow::Another
        }
    }
}

/// The library's folder, by the index files in it ([`Index::folder_now`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FolderNow {
    /// Those this index was read from or written to.
    Same,
    /// None any more: its disk is not there.
    Gone,
    /// Others: another disk is mounted there, or a copy was put in their place.
    Another,
}

impl FolderNow {
    /// Why nothing is written to the folder `dir`; `None`: it may be.
    pub(crate) fn refusal(self, dir: &Path) -> Option<String> {
        let dir = dir.display();
        match self {
            FolderNow::Same => None,
            FolderNow::Gone => Some(format!(
                "{dir}: the library's index isn't there now (its disk not mounted?): its items \
                 are kept as they were, and nothing is written there until it is back (or the library is opened again, to \
                 begin a new one there)"
            )),
            FolderNow::Another => Some(format!(
                "{dir}: another index is in the library's folder now (a disk mounted there \
                 since?): nothing is written over it"
            )),
        }
    }
}

/// The index as its files hold it now.
#[derive(Debug, Default, Clone)]
pub(crate) struct Written {
    /// The files as last read or written; `None`: not looked at (a share's, which has a look
    /// of its own, [`super::shared`]).
    seen: Option<FilesSeen>,
    /// `seen` is from before this index's last write, the files not looked at since (the
    /// look failed): others there now are its own.
    unseen: bool,
    /// Whether the files hold the index as below (`false`: the next write is whole).
    known: bool,
    /// The files as read held something that couldn't be read (a record cut short or
    /// damaged, an index kept as JSON before): the next write is whole, so nothing is
    /// written after bytes no one can read past.
    unreadable: bool,
    items: BTreeMap<String, Entry>,
    trash: BTreeMap<String, Trashed>,
    replaced: BTreeMap<String, Replaced>,
    unneeded: BTreeMap<String, Unneeded>,
    /// (Kept up to date part by part as sets' parts are written: never copied whole but
    /// when a whole set is written, or the whole index.)
    sets: BTreeMap<String, Set>,
    aliases: BTreeMap<String, String>,
    marks: BTreeMap<String, BTreeSet<String>>,
    meta: Value,
    gone: Gone,
    /// The journal's lines and bytes.
    lines: usize,
    bytes: u64,
    /// The snapshot's bytes (0: not known).
    snapshot: u64,
    /// The journal is long, and couldn't be folded into the snapshot: not tried again until
    /// then.
    fold_after: Option<Instant>,
    /// The next write's records joined into one where their kinds differ
    /// ([`Index::save_as_one`]).
    pub(super) together: bool,
}

impl Written {
    /// What the files hold once `ix` is written whole, with `sets` as its sets.
    pub(super) fn of(ix: &Index, sets: &Sets) -> Written {
        Written {
            seen: None,
            unseen: false,
            known: true,
            items: ix.items.clone(),
            trash: ix.trash.clone(),
            replaced: ix.replaced.clone(),
            unneeded: ix.unneeded.clone(),
            sets: (**sets).clone(),
            aliases: ix.aliases.clone(),
            marks: ix.marks.clone(),
            meta: ix.meta_json(),
            gone: ix.gone.clone(),
            lines: 0,
            bytes: 0,
            snapshot: 0,
            unreadable: false,
            fold_after: None,
            together: false,
        }
    }

    /// Whether the journal is to be folded into the snapshot. (A large library's was at the
    /// same length as a small one's, its whole index written again and again while many items
    /// changed.)
    fn long(&self) -> bool {
        let bytes = FOLD_BYTES.max(self.snapshot / 2);
        let lines = (FOLD_LINES as u64).saturating_mul(bytes) / FOLD_BYTES;
        (self.lines as u64 >= lines || self.bytes >= bytes)
            && self.fold_after.is_none_or(|t| Instant::now() >= t)
    }

    /// The files as just read by [`Index::load`] (`ix.written`), taken as what they hold
    /// (a share followed): known unless something in them couldn't be read, their
    /// journal's real length kept (so it is folded in when long).
    pub(super) fn as_read(ix: &Index) -> Written {
        let mut w = ix.written.borrow().clone();
        w.known = !w.unreadable;
        w.seen = None;
        w.unseen = false;
        w
    }

    /// This index just wrote its files, or tried to: as they look now (`dir`: the library's
    /// folder). As before when the snapshot is gone: no write takes it away, its disk went.
    /// When they can't be looked at, what was seen is marked old, and the next write looks.
    fn see_again(&mut self, dir: &Path) {
        let Some(was) = &self.seen else {
            return;
        };
        match FilesSeen::now(dir) {
            Ok(now) if was.folder(&now) != FolderNow::Gone => {
                self.seen = Some(now);
                self.unseen = false;
            }
            Ok(_) => {}
            Err(_) => self.unseen = true,
        }
    }

    /// The library's folder with its files as `now`, against those last seen. Seen before
    /// a write of its own only: other files are not another index's.
    fn folder(&self, now: &FilesSeen) -> FolderNow {
        match self.seen.as_ref().map(|seen| seen.folder(now)) {
            None => FolderNow::Same,
            Some(FolderNow::Another) if self.unseen => FolderNow::Same,
            Some(at) => at,
        }
    }
}

impl Index {
    /// Whether the library's folder still has the index files this index was read from or
    /// last written to; an error when they can't be looked at.
    pub(crate) fn folder_now(&self) -> io::Result<FolderNow> {
        let w = self.written.borrow();
        match w.seen {
            Some(_) => Ok(w.folder(&FilesSeen::now(&self.dir)?)),
            None => Ok(FolderNow::Same),
        }
    }

    /// Whether the library's folder is known to be this index's ([`folder_now`](Self::folder_now)):
    /// what is kept there by item may be tidied by it.
    pub(crate) fn folder_is_same(&self) -> bool {
        matches!(self.folder_now(), Ok(FolderNow::Same))
    }

    /// The index that is in the library's folder now, to be held in place of this one. Its
    /// feed goes on past this one's, with none of either's changes: whoever followed this
    /// one is told that some were missed, and reads the catalog again.
    pub(crate) fn read_anew(&self) -> io::Result<Index> {
        let mut now = Index::load(&self.dir)?;
        now.gone_kept_s = self.gone_kept_s;
        now.stop = self.stop.clone();
        now.shares_apart = self.shares_apart;
        // (As at the library's open: what a stop left in the trash unlisted.)
        now.take_in_aside_note();
        now.seq = now.seq.max(self.seq) + 1;
        now.changes.clear();
        now.set_events_start();
        Ok(now)
    }
}

impl Written {
    /// Whether it says what the files hold (`false`: nothing read or written yet).
    pub(super) fn is_known(&self) -> bool {
        self.known
    }
    /// Whether nothing was ever read or written. (Not so after a write that failed, which
    /// leaves what was there before.)
    pub(super) fn never_read(&self) -> bool {
        !self.is_known() && self.items.is_empty() && self.trash.is_empty()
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

/// Items kept aside, as the index lists them ([`Index::gone`]).
type Gone = VecDeque<(Entry, u64, bool)>;

/// What of the items kept aside `now` differs from `was`: `{"gone_part": {"out": [ids],
/// "put": [as in "gone"]}}`, those of `was` that are no more there or are otherwise, and those
/// new or otherwise, at the end of the list in their order. The whole list (`{"gone"}`) when
/// that doesn't say it: one with an id in it twice, one put elsewhere than at the end, or one
/// changed in more than half of it.
fn gone_part(now: &Gone, was: &Gone) -> Value {
    let whole = || json!({ "gone": super::store::gone_json(now) });
    let by_id = |l: &Gone| -> HashMap<String, usize> {
        l.iter()
            .enumerate()
            .map(|(n, (e, ..))| (e.id.clone(), n))
            .collect()
    };
    let (is, had) = (by_id(now), by_id(was));
    if is.len() != now.len() || had.len() != was.len() {
        return whole();
    }
    // (Those of `was` still as they were, which `now` must begin with, in their order.)
    let mut kept = 0;
    let mut out = Vec::new();
    for g in was {
        match is.get(&g.0.id) {
            Some(n) if now[*n] == *g => {
                if *n != kept {
                    return whole();
                }
                kept += 1;
            }
            _ => out.push(g.0.id.as_str()),
        }
    }
    let put = now.len() - kept;
    if (out.len() + put) * 2 > now.len() {
        return whole();
    }
    json!({ "gone_part": {"out": out, "put": super::store::gone_json(now.range(kept..))} })
}

/// A [`gone_part`] record's `v` taken into `gone`: whether it was one.
fn take_gone_part(gone: &mut Gone, v: &Value) -> bool {
    let (Some(_), Some(_)) = (v["out"].as_array(), v["put"].as_array()) else {
        return false;
    };
    let put = super::store::gone_from(&v["put"]);
    let mut named: HashSet<String> = super::strings(&v["out"]).into_iter().collect();
    named.extend(put.iter().map(|(e, ..)| e.id.clone()));
    gone.retain(|(e, ..)| !named.contains(&e.id));
    gone.extend(put);
    true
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
    unneeded: Vec<(String, Option<Unneeded>)>,
    aliases: Option<BTreeMap<String, String>>,
    marks: Option<BTreeMap<String, BTreeSet<String>>>,
    meta: Option<Value>,
    gone: Option<Gone>,
}

impl Undo {
    fn put_back(self, w: &mut Written) {
        put_back(&mut w.items, self.items);
        put_back(&mut w.trash, self.trash);
        put_back(&mut w.replaced, self.replaced);
        put_back(&mut w.unneeded, self.unneeded);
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

/// `ix` (with `sets` as its sets) written whole: the snapshot, then the journal and an index
/// kept as JSON taken away.
fn write_whole(ix: &Index, sets: &Sets) -> io::Result<()> {
    idn_common::fsutil::write_private(&ix.file(), &snapshot_bytes(&ix.snapshot_with(sets)))?;
    // (Its records are all in the snapshot now; so is a JSON index brought over, kept
    // beside once as it was.)
    for gone in [
        journal_path(ix),
        ix.dir.join(META_DIR).join(OLD_JOURNAL_FILE),
    ] {
        match std::fs::remove_file(gone) {
            // (On the disk before a new journal is begun.)
            Ok(()) => {
                let _ = idn_common::fsutil::sync_dir(&ix.dir.join(META_DIR));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let old = ix.old_file();
    if old.is_file() {
        std::fs::rename(&old, old.with_extension("json.old"))?;
    }
    Ok(())
}

/// Whether [`save`] would write anything of `ix`, a share's part (which has no sets), whose
/// files hold `w`.
pub(super) fn differs(ix: &Index, w: &Written) -> bool {
    !w.known
        || w.long()
        || ix.items != w.items
        || ix.trash != w.trash
        || ix.replaced != w.replaced
        || ix.unneeded != w.unneeded
        || ix.aliases != w.aliases
        || ix.marks != w.marks
        || ix.gone != w.gone
        || ix.meta_json() != w.meta
}

/// Writes `ix` (with `sets` as its sets): its changes as journal lines, or (nothing known of
/// the files) the whole snapshot with the journal removed; the journal is folded into the
/// snapshot after that when it is long, or for `whole`. (The change first: with a disk too
/// full for a whole snapshot it was in no file.) Refused, nothing written, when the library's
/// folder has other index files than those last read or written ([`FolderNow`]).
pub(super) fn save(ix: &Index, sets: &Sets, whole: bool) -> io::Result<()> {
    let mut w = ix.written.borrow_mut();
    let together = std::mem::take(&mut w.together);
    if w.seen.is_some()
        && let Some(why) = w.folder(&FilesSeen::now(&ix.dir)?).refusal(&ix.dir)
    {
        return Err(io::Error::other(why));
    }
    // The index's own folder is made for a new library alone. One whose files were seen
    // there has it: missing now, its disk went since the look above, and made here the
    // index was written into the empty folder its disk is mounted on.
    let meta = ix.dir.join(META_DIR);
    if w.seen
        .as_ref()
        .is_some_and(|seen| seen.0.iter().any(Option::is_some))
    {
        if !meta.is_dir() {
            return Err(io::Error::other(
                FolderNow::Gone.refusal(&ix.dir).unwrap_or_default(),
            ));
        }
    } else {
        std::fs::create_dir_all(&meta)?;
    }
    // (What changed in the sets since the last write: what this one looks at. Taken, so
    // a write that fails from here on leaves the files unknown: the next one is whole.)
    let touched = sets.take_touched();
    let wrote = if w.known {
        append_changes(ix, sets, &mut w, together, touched)
    } else {
        Ok(())
    };
    if w.known && !whole && !w.long() {
        return wrote;
    }
    if wrote.is_err() && !whole {
        return wrote;
    }
    if w.unreadable {
        // (Only what could be read goes on: the rest is kept for a person, not written over.)
        let journal = journal_path(ix);
        if journal.is_file() {
            idn_common::fsutil::copy_aside(&journal)?;
        }
        w.unreadable = false;
    }
    // (With the changes in the journal, a snapshot that can't be written loses nothing.)
    let kept = w.known;
    w.known = false;
    let wrote = write_whole(ix, sets);
    if wrote.is_ok() {
        let seen = w.seen.take();
        *w = Written::of(ix, sets);
        w.seen = seen;
        w.snapshot = snapshot_len(ix);
    } else {
        w.known = kept;
        w.fold_after = Some(Instant::now() + FOLD_AGAIN);
    }
    w.see_again(&ix.dir);
    match wrote {
        Err(e) if kept && !whole => {
            idn_open_protocol::log::log(&format!(
                "library: {}: the journal not folded into it, tried again later: {e}",
                ix.file().display()
            ));
            Ok(())
        }
        r => r,
    }
}

/// What of `ix` differs from what its files hold (`w`, brought up to it) added to the
/// journal, the sets as [`diff_sets`] takes them.
fn append_changes(
    ix: &Index,
    sets: &Sets,
    w: &mut Written,
    together: bool,
    touched: BTreeMap<String, Touch>,
) -> io::Result<()> {
    let mut undo = Undo::default();
    let mut out: Vec<Value> = Vec::new();
    // (Before the items: a write cut short never leaves an item without its object's key
    // and the object noted nowhere.)
    diff(
        &ix.unneeded,
        &mut w.unneeded,
        |u| json!({ "unneeded": u.to_json() }),
        |name| json!({ "unneeded_gone": name }),
        &mut out,
        &mut undo.unneeded,
    );
    // (Before the items as well: a copy an item has no more, or a set that was deleted, may be
    // in its version alone. Versions gone are written after the sets: one given back is in both
    // for a moment, never in neither.)
    let mut versions = Vec::new();
    diff(
        &ix.replaced,
        &mut w.replaced,
        |r| json!({ "replaced": r.to_json() }),
        |id| json!({ "replaced_gone": id }),
        &mut versions,
        &mut undo.replaced,
    );
    let (versions_gone, versions): (Vec<Value>, Vec<Value>) = versions
        .into_iter()
        .partition(|v| v.get("replaced_gone").is_some());
    out.extend(versions);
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
    diff_sets(sets, &mut w.sets, touched, &mut out);
    out.extend(versions_gone);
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
        // (After the items: a write cut short between them leaves an item that is back still
        // expected too, never one that is neither.)
        out.push(gone_part(&ix.gone, &w.gone));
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
    w.see_again(&ix.dir);
    if wrote.is_err() {
        // (What the files hold is unknown now: the next write is whole. What they held
        // before is kept: a share read again meanwhile isn't taken as having this. The
        // sets' copies aren't put back: nothing reads them before that whole write.)
        undo.put_back(w);
        w.known = false;
    }
    wrote?;
    w.lines += out.len();
    w.bytes += text.len() as u64;
    Ok(())
}

/// The length of `ix`'s snapshot (0: none, or not known).
fn snapshot_len(ix: &Index) -> u64 {
    std::fs::metadata(ix.file()).map_or(0, |m| m.len())
}

/// How many lines `ix`'s journal holds.
pub(super) fn lines(ix: &Index) -> usize {
    ix.written.borrow().lines
}

/// `bytes` added at the end of the journal at `path` (made, private, if missing), on the
/// disk before this returns. Whether it was made: its folder is synced then too. (The folder
/// wasn't, and a power cut a moment later could leave no journal at all, with every change
/// answered as done in it.)
fn append(path: &std::path::Path, bytes: &[u8]) -> io::Result<bool> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    let made = !path.exists();
    let mut f = o.open(path)?;
    if made {
        idn_common::fsutil::sync_folder_of(path);
    }
    f.write_all(bytes)?;
    f.sync_data()?;
    Ok(made)
}

/// The journal taken into `ix`, just read from its snapshot (`old`: a JSON index, whose
/// JSON-lines journal is read instead). Its next write is whole when there was any
/// journal (folded in), and always for a JSON index (written in this form). `seen`: the
/// files as they looked before the snapshot was read (one put in their place meanwhile is
/// another index to the next write).
pub(super) fn replay(ix: &mut Index, old: bool, seen: FilesSeen) -> io::Result<()> {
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
    w.seen = Some(seen);
    w.snapshot = snapshot_len(ix);
    w.unreadable = old || unreadable.get();
    if !old {
        w.lines = lines;
        w.bytes = b.len() as u64;
    }
    // (Folded into the snapshot at the next write; items left out as not held here gone
    // from the files with it.)
    w.known = !w.unreadable && lines == 0 && ix.file().is_file() && ix.not_held.is_empty();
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
        "item" => {
            if !ix.take_item(x) {
                return false;
            }
        }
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
        "unneeded" => match Unneeded::from_json(x) {
            Some(u) => {
                ix.unneeded.insert(u.name(), u);
            }
            None => return false,
        },
        "unneeded_gone" => {
            let Some(name) = s(x) else { return false };
            ix.unneeded.remove(&name);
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
        "gone_part" => return take_gone_part(&mut ix.gone, x),
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests;
