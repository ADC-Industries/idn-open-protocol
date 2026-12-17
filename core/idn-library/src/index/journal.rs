//! The index's files: a snapshot ([`super::INDEX_FILE`]) and a journal of what changed
//! since ([`JOURNAL_FILE`]), each record the whole state then of one item, set, alias,
//! holder's marks or setting (or that it went), or a holder's marks added or taken away.
//! The journal is read after the snapshot, in order, at every load, and folded into the
//! snapshot once long ([`FOLD_LINES`], [`FOLD_BYTES`]), at the first write after a load
//! that read one, and at the library's close.
//!
//! Records are CBOR ([`super::cbor`]: numbered field names, ids and SHA-256s as bytes),
//! each framed by its length and a CRC-32: a record cut short or damaged (the machine
//! stopped mid-write) is found, and it and anything after it left out. Each file starts
//! with its own 8 bytes ([`INDEX_MAGIC`], [`JOURNAL_MAGIC`]). An index kept before this
//! form (`index.json` and its JSON-lines journal) is read once and written in this form at
//! the next write; `index.json` is kept beside as `index.json.old`.
//!
//! Records hold whole states, so reading the journal again over a newer snapshot (a fold
//! cut between writing the snapshot and removing the journal) ends in the same index.
//!
//! What was written is kept beside the index ([`Written`]): a write compares the index
//! with it and writes only what differs. (Not an embedded database: those aren't safe on
//! a network share, where a library may live.)

use super::{Entry, Index, META_DIR, Replaced, Set, Trashed};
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
    sets: BTreeMap<String, Set>,
    aliases: BTreeMap<String, String>,
    marks: BTreeMap<String, BTreeSet<String>>,
    meta: Value,
    gone: VecDeque<(Entry, u64)>,
    /// The journal's lines and bytes.
    lines: usize,
    bytes: u64,
}

impl Written {
    /// What the files hold once `ix` is written whole.
    pub(super) fn of(ix: &Index) -> Written {
        Written {
            known: true,
            items: ix.items.clone(),
            trash: ix.trash.clone(),
            replaced: ix.replaced.clone(),
            sets: ix.sets.clone(),
            aliases: ix.aliases.clone(),
            marks: ix.marks.clone(),
            meta: ix.meta_json(),
            gone: ix.gone.clone(),
            lines: 0,
            bytes: 0,
            unreadable: false,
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

/// Lines for what of `now` differs from `was` (`was` brought up to `now`).
fn diff<V: Clone + PartialEq>(
    now: &BTreeMap<String, V>,
    was: &mut BTreeMap<String, V>,
    put: impl Fn(&V) -> Value,
    gone: impl Fn(&str) -> Value,
    out: &mut Vec<Value>,
) {
    for (k, v) in now {
        if was.get(k) != Some(v) {
            out.push(put(v));
            was.insert(k.clone(), v.clone());
        }
    }
    let left: Vec<String> = was
        .keys()
        .filter(|k| !now.contains_key(*k))
        .cloned()
        .collect();
    for k in left {
        out.push(gone(&k));
        was.remove(&k);
    }
}

/// Writes `ix`: its changes as journal lines, or (`whole`, or the journal long, or
/// nothing known of the files) the whole snapshot with the journal removed.
pub(super) fn save(ix: &Index, whole: bool) -> io::Result<()> {
    let mut w = ix.written.borrow_mut();
    std::fs::create_dir_all(ix.dir.join(META_DIR))?;
    if whole || !w.known || w.lines >= FOLD_LINES || w.bytes >= FOLD_BYTES {
        w.known = false;
        idn_common::fsutil::write_private(&ix.file(), &snapshot_bytes(&ix.snapshot()))?;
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
        *w = Written::of(ix);
        return Ok(());
    }
    let before = w.clone();
    let mut out: Vec<Value> = Vec::new();
    diff(
        &ix.items,
        &mut w.items,
        |e| json!({ "item": e.to_json() }),
        |id| json!({ "item_gone": id }),
        &mut out,
    );
    diff(
        &ix.trash,
        &mut w.trash,
        |t| json!({ "trash": t.to_json() }),
        |id| json!({ "trash_gone": id }),
        &mut out,
    );
    diff(
        &ix.replaced,
        &mut w.replaced,
        |r| json!({ "replaced": r.to_json() }),
        |id| json!({ "replaced_gone": id }),
        &mut out,
    );
    diff(
        &ix.sets,
        &mut w.sets,
        |s| json!({ "set": s.to_json() }),
        |id| json!({ "set_gone": id }),
        &mut out,
    );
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
    );
    w.aliases = ix.aliases.clone();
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
    w.marks = ix.marks.clone();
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
        w.meta = meta;
    }
    if ix.gone != w.gone {
        out.push(json!({ "gone": ix.gone_json() }));
        w.gone = ix.gone.clone();
    }
    if out.is_empty() {
        return Ok(());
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
        // before is kept: a share read again meanwhile isn't taken as having this.)
        *w = before;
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
                .is_some_and(|v| take_line(ix, &v));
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
                    if !take_line(ix, v) {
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
    let mut w = Written::of(ix);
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
/// change, with the feed's place beside it (`seq`) when that moved too.
fn take_line(ix: &mut Index, v: &Value) -> bool {
    let Some(o) = v.as_object().filter(|o| !o.is_empty()) else {
        return false;
    };
    o.iter().all(|(op, x)| take_op(ix, op, x))
}

/// One change of a record taken into `ix`: whether it was one.
fn take_op(ix: &mut Index, op: &str, x: &Value) -> bool {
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
        use crate::index::{SetEntry, SetFolder};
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
                ..Default::default()
            },
        );
        s.folders.insert(
            f1.into(),
            SetFolder {
                id: f1.into(),
                name: "Music".into(),
                parent: None,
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
        assert_eq!(back.sets[sid], s);
        let _ = std::fs::remove_dir_all(&d);
    }
}
