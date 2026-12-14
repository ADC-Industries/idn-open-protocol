//! The index's journal: what changed since the snapshot (`index.json`), one JSON line per
//! item, set, alias, holder's marks or setting changed, each the thing's whole state then
//! (or that it went). Read after the snapshot, in order, at every load; folded into the
//! snapshot once long ([`FOLD_LINES`], [`FOLD_BYTES`]), at the first write after a load
//! that read one, and at the library's close.
//!
//! Lines hold whole states, so reading the journal again over a newer snapshot (a fold
//! cut between writing the snapshot and removing the journal) ends in the same index. A
//! last line cut short (the machine stopped mid-write) is left out.
//!
//! What was written is kept beside the index ([`Written`]): a write compares the index
//! with it and writes only what differs. (Not an embedded database: those aren't safe on
//! a network share, where a library may live.)

use super::{Entry, Index, META_DIR, Set, Trashed};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Write as _};
use std::path::PathBuf;

/// The journal's file in the library's [`META_DIR`].
pub const JOURNAL_FILE: &str = "index.journal";
/// The journal is folded into the snapshot once it has this many lines…
const FOLD_LINES: usize = 5_000;
/// …or this many bytes.
const FOLD_BYTES: u64 = 16 * 1024 * 1024;

/// The index as its files hold it now.
#[derive(Debug, Default)]
pub struct Written {
    /// Whether the files hold the index as below (`false`: the next write is whole).
    known: bool,
    items: BTreeMap<String, Entry>,
    trash: BTreeMap<String, Trashed>,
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
    fn of(ix: &Index) -> Written {
        Written {
            known: true,
            items: ix.items.clone(),
            trash: ix.trash.clone(),
            sets: ix.sets.clone(),
            aliases: ix.aliases.clone(),
            marks: ix.marks.clone(),
            meta: ix.meta_json(),
            gone: ix.gone.clone(),
            lines: 0,
            bytes: 0,
        }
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
        idn_common::fsutil::write_private(&ix.file(), ix.snapshot().to_string().as_bytes())?;
        // (Its lines are all in the snapshot now.)
        match std::fs::remove_file(journal_path(ix)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        *w = Written::of(ix);
        return Ok(());
    }
    let mut out = Vec::new();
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
    let named: BTreeMap<String, (String, BTreeSet<String>)> = ix
        .marks
        .iter()
        .map(|(h, s)| (h.clone(), (h.clone(), s.clone())))
        .collect();
    let mut was_named: BTreeMap<String, (String, BTreeSet<String>)> = w
        .marks
        .iter()
        .map(|(h, s)| (h.clone(), (h.clone(), s.clone())))
        .collect();
    diff(
        &named,
        &mut was_named,
        |(h, s)| json!({ "marks": [h, s] }),
        |h| json!({ "marks_gone": h }),
        &mut out,
    );
    w.marks = ix.marks.clone();
    let meta = ix.meta_json();
    if meta != w.meta {
        out.push(json!({ "meta": meta }));
        w.meta = meta;
    }
    if ix.gone != w.gone {
        out.push(json!({ "gone": ix.gone_json() }));
        w.gone = ix.gone.clone();
    }
    if out.is_empty() {
        return Ok(());
    }
    let mut text = String::new();
    for v in &out {
        text.push_str(&v.to_string());
        text.push('\n');
    }
    let wrote = append(&journal_path(ix), text.as_bytes());
    if wrote.is_err() {
        // (What the files hold is unknown now: the next write is whole.)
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

/// The journal's lines taken into `ix`, just read from its snapshot. Its next write is
/// whole when there were any (the journal folded in).
pub(super) fn replay(ix: &mut Index) -> io::Result<()> {
    let path = journal_path(ix);
    let text = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
        }
    };
    let mut lines = 0;
    for (n, line) in text.split(|b| *b == b'\n').enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let taken = serde_json::from_slice::<Value>(line)
            .ok()
            .is_some_and(|v| take_line(ix, &v));
        if !taken {
            // (The last line cut short by a stop mid-write; anything after it isn't
            // trusted either.)
            idn_open_protocol::log::log(&format!(
                "library: {} line {}: not read (and none after it)",
                path.display(),
                n + 1
            ));
            break;
        }
        lines += 1;
    }
    let mut w = Written::of(ix);
    // (Folded into the snapshot at the next write.)
    w.known = lines == 0 && ix.file().is_file();
    *ix.written.borrow_mut() = w;
    Ok(())
}

/// One journal line taken into `ix`: whether it was one.
fn take_line(ix: &mut Index, v: &Value) -> bool {
    let Some((op, x)) = v.as_object().and_then(|o| o.iter().next()) else {
        return false;
    };
    let s = |x: &Value| x.as_str().map(str::to_owned);
    match op.as_str() {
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
        "marks_gone" => {
            let Some(h) = s(x) else { return false };
            ix.marks.remove(&h);
        }
        "meta" => ix.take_meta(x),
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

    #[test]
    fn changes_go_to_the_journal_and_come_back() {
        let d = dir("back");
        let mut ix = Index::load(&d).unwrap();
        ix.put(entry("a1", "x.mp4"));
        ix.save().unwrap();
        // (The first write is whole.)
        assert!(!journal_path(&ix).exists());
        ix.put(entry("b2", "y.mp4"));
        ix.take("a1");
        ix.put_alias("a1", "b2");
        ix.sets.insert(
            "s1".into(),
            Set {
                id: "s1".into(),
                name: "Sunday".into(),
                items: vec!["b2".into()],
                ..Default::default()
            },
        );
        ix.top_sets.push("s1".into());
        ix.marks.insert("h".into(), ["b2".to_owned()].into());
        ix.seq = 7;
        ix.save().unwrap();
        let j = std::fs::read_to_string(journal_path(&ix)).unwrap();
        assert_eq!(j.lines().count(), 6, "{j}");
        // Nothing more changed: nothing written.
        ix.save().unwrap();
        assert_eq!(
            std::fs::read_to_string(journal_path(&ix))
                .unwrap()
                .lines()
                .count(),
            6
        );
        let back = Index::load(&d).unwrap();
        assert!(back.get("b2").is_some() && back.items.get("a1").is_none());
        assert_eq!(back.get("a1").map(|e| e.id.as_str()), Some("b2"));
        assert_eq!(back.aliases_of("b2"), vec!["a1".to_owned()]);
        assert_eq!(back.sets["s1"].name, "Sunday");
        assert_eq!(back.top_sets, vec!["s1".to_owned()]);
        assert_eq!(back.holders("a1"), vec!["h".to_owned()]);
        assert_eq!(back.seq, 7);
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
        ix.put(entry("a1", "x.mp4"));
        ix.save().unwrap();
        ix.put(entry("b2", "y.mp4"));
        ix.save().unwrap();
        let p = journal_path(&ix);
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(br#"{"item": {"id": "c3", "pa"#).unwrap();
        drop(f);
        let back = Index::load(&d).unwrap();
        assert!(back.get("b2").is_some());
        assert!(back.get("c3").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn read_again_over_a_newer_snapshot_ends_the_same() {
        let d = dir("refold");
        let mut ix = Index::load(&d).unwrap();
        ix.put(entry("a1", "x.mp4"));
        ix.save().unwrap();
        let mut e = entry("a1", "x.mp4");
        e.title = "one".into();
        ix.put(e.clone());
        ix.save().unwrap();
        e.title = "two".into();
        ix.put(e);
        ix.take("a1");
        ix.put(entry("b2", "y.mp4"));
        ix.save().unwrap();
        // A fold cut after the snapshot, before the journal went.
        let j = std::fs::read(journal_path(&ix)).unwrap();
        ix.save_whole().unwrap();
        std::fs::write(journal_path(&ix), j).unwrap();
        let back = Index::load(&d).unwrap();
        assert_eq!(back.items, ix.items);
        let _ = std::fs::remove_dir_all(&d);
    }
}
