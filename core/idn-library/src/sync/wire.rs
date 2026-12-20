//! Records as they travel through the place: batches, parts, changes, encoding.

use super::*;

/// `records` in batches of at most [`BATCH_MAX`] records and [`BATCH_BYTES`] bytes. One
/// record larger than that alone (a set of very many entries) goes as parts
/// ([`parts`]), each a record of its own, put together again where they are read
/// ([`Whole`]).
pub(super) fn batches(records: &[Value]) -> Vec<Vec<Value>> {
    let mut out: Vec<Vec<Value>> = Vec::new();
    let mut cur: Vec<Value> = Vec::new();
    let mut bytes = 0;
    let split: Vec<Value> = records
        .iter()
        .flat_map(|r| {
            let b = encode(r);
            if b.len() > BATCH_BYTES {
                parts(r["id"].as_str().unwrap_or(""), &b)
            } else {
                vec![r.clone()]
            }
        })
        .collect();
    for r in &split {
        let size = encode(r).len();
        if !cur.is_empty() && (cur.len() >= BATCH_MAX || bytes + size > BATCH_BYTES) {
            out.push(std::mem::take(&mut cur));
            bytes = 0;
        }
        bytes += size;
        cur.push(r.clone());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The bytes of one part of a record sent in parts (as base64 they stay well inside a
/// batch).
pub(super) const PART_BYTES: usize = 384 << 10;

/// A record too large for one batch (its encoded `bytes`; `id`: what it is about, for a
/// reader's log) as parts in order: `{"t": "part", "id", "key", "i", "n", "b"}`, `key`
/// the same on all of one record, `b` the part's bytes as base64.
pub(super) fn parts(id: &str, bytes: &[u8]) -> Vec<Value> {
    use sha2::{Digest, Sha256};
    let key = idn_common::hex::hex(&Sha256::digest(bytes)[..8]);
    let n = bytes.len().div_ceil(PART_BYTES);
    bytes
        .chunks(PART_BYTES)
        .enumerate()
        .map(|(i, c)| {
            json!({"t": "part", "id": id, "key": key, "i": i, "n": n,
                   "b": idn_common::text::base64(c)})
        })
        .collect()
}

/// A campus's records as they are read from its batches, those sent in parts
/// ([`parts`]) put together again. Records count as read only up to a batch that ends
/// with no record half here: one whose last parts are not in the place yet is read
/// again, whole, when they are.
#[derive(Default)]
pub(super) struct Whole {
    /// The records read whole, up to the last batch that ended between records.
    pub(super) recs: VecDeque<Value>,
    /// Those read since, and the parts of the record being put together (its key).
    pub(super) since: Vec<Value>,
    pub(super) open: Option<(String, Vec<u8>, u64)>,
}

impl Whole {
    /// One batch's records read. Whether everything so far is whole (the batch counts
    /// as read).
    pub(super) fn batch(&mut self, records: Vec<Value>) -> bool {
        for r in records {
            if r["t"] != "part" {
                // (A record between the parts of another: that one was never finished.)
                self.open = None;
                self.since.push(r);
                continue;
            }
            let (key, i) = (
                r["key"].as_str().unwrap_or(""),
                r["i"].as_u64().unwrap_or(0),
            );
            let Some(b) = r["b"].as_str().and_then(idn_common::text::unbase64) else {
                self.open = None;
                continue;
            };
            match &mut self.open {
                Some((k, bytes, next)) if k == key && *next == i => {
                    bytes.extend_from_slice(&b);
                    *next += 1;
                }
                _ if i == 0 => self.open = Some((key.to_owned(), b, 1)),
                // (Not the part that comes next: what was begun is left.)
                _ => self.open = None,
            }
            if let Some((_, bytes, next)) = &self.open
                && Some(*next) == r["n"].as_u64()
            {
                match decode(bytes) {
                    Some(v) => self.since.push(v),
                    None => idn_open_protocol::log::log(&format!(
                        "library: sync: a change sent in parts can't be read: left out: {}",
                        r["id"].as_str().unwrap_or("")
                    )),
                }
                self.open = None;
            }
        }
        if self.open.is_some() {
            return false;
        }
        self.recs.extend(self.since.drain(..));
        true
    }
}

/// A set whose state is larger than this (encoded) has only its last two states kept…
pub(super) const HIST_LARGE: usize = 256 << 10;
/// …and one larger than this is sent as what changed ([`changes`]) when that is less
/// than half of it.
pub(super) const WHOLE_UNDER: usize = 16 << 10;

/// A set holding at least this many items and entries is remembered when it is found
/// as agreed ([`Link::same`]).
pub(super) const SAME_FROM: usize = 2000;

/// The maps of a set's state that hold one thing a key.
pub(super) const BY_THING: [&str; 5] = ["entries", "folders", "layout", "placed", "ordered"];

/// What changed from set state `a` to `b`: `{"top": {field: value}, "gone": [fields],
/// MAP: {"set": {key: value}, "del": [keys]}}` for each of [`BY_THING`] that both hold
/// as maps. [`changed`] makes `b` of `a` and it.
pub(super) fn changes(a: &Value, b: &Value) -> Value {
    let (Some(am), Some(bm)) = (a.as_object(), b.as_object()) else {
        return json!({"top": b});
    };
    let mut d = Map::new();
    let (mut top, mut gone) = (Map::new(), Vec::new());
    for (k, v) in bm {
        let was = am.get(k);
        if was == Some(v) {
            continue;
        }
        match (was.and_then(Value::as_object), v.as_object()) {
            (Some(x), Some(y)) if BY_THING.contains(&k.as_str()) => {
                let set: Map<String, Value> = y
                    .iter()
                    .filter(|(i, t)| x.get(*i) != Some(*t))
                    .map(|(i, t)| (i.clone(), t.clone()))
                    .collect();
                let del: Vec<&String> = x.keys().filter(|i| !y.contains_key(*i)).collect();
                d.insert(k.clone(), json!({"set": set, "del": del}));
            }
            _ => {
                top.insert(k.clone(), v.clone());
            }
        }
    }
    gone.extend(am.keys().filter(|k| !bm.contains_key(*k)).cloned());
    d.insert("top".into(), Value::Object(top));
    d.insert("gone".into(), json!(gone));
    Value::Object(d)
}

/// Set state `a` with the changes `d` ([`changes`]) made.
pub(super) fn changed(a: &Value, d: &Value) -> Value {
    let mut out = a.clone();
    let Some(o) = out.as_object_mut() else {
        return d["top"].clone();
    };
    for k in strs(&d["gone"]) {
        o.remove(&k);
    }
    for (k, v) in d["top"].as_object().into_iter().flatten() {
        o.insert(k.clone(), v.clone());
    }
    for k in BY_THING {
        let Some(c) = d.get(k) else { continue };
        let Some(m) = o.get_mut(k).and_then(Value::as_object_mut) else {
            continue;
        };
        for i in strs(&c["del"]) {
            m.remove(&i);
        }
        for (i, t) in c["set"].as_object().into_iter().flatten() {
            m.insert(i.clone(), t.clone());
        }
    }
    out
}

/// A set's change `r` with the set's whole state in it (`now`): as it came, or, when it
/// came as what changed (`d`, made from the state with hash `was`, giving the state
/// with hash `h`), made from that state as this campus keeps it. `None`: that state
/// isn't kept here, or doesn't give `h`; the set is asked for whole ([`Link::need`]).
pub(super) fn whole(l: &mut Link, r: &Value) -> Option<Value> {
    if r["k"] != "set" {
        return Some(r.clone());
    }
    let id = r["id"].as_str().unwrap_or("");
    if r["d"].is_null() {
        l.need.remove(id);
        return Some(r.clone());
    }
    let was = r["was"].as_str().unwrap_or("");
    let from = l
        .sets
        .get(id)
        .into_iter()
        .chain(l.hist.get(id).into_iter().flatten())
        .find(|v| hash(v) == was);
    let now = from
        .map(|a| changed(a, &r["d"]))
        .filter(|n| r["h"].as_str() == Some(hash(n).as_str()));
    let Some(now) = now else {
        l.need.insert(id.to_owned(), was.to_owned());
        return None;
    };
    let mut out = r.clone();
    if let Some(m) = out.as_object_mut() {
        m.remove("d");
        m.remove("h");
        m.insert("now".into(), now);
    }
    Some(out)
}

/// A batch's path in the place.
pub(super) fn batch_path(top: &str, campus: &str, n: u64) -> String {
    format!("{top}/c/{campus}/{n:012}")
}

pub(super) fn encode(v: &Value) -> Vec<u8> {
    index::cbor::encode(v)
}

pub(super) fn decode(b: &[u8]) -> Option<Value> {
    index::cbor::decode(b)
}

/// `v` as text with its keys in order, at every depth (the same state, the same text).
pub(super) fn canonical(v: &Value) -> String {
    fn put(v: &Value, out: &mut String) {
        match v {
            Value::Object(m) => {
                out.push('{');
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String(k.clone()).to_string());
                    out.push(':');
                    put(&m[k], out);
                }
                out.push('}');
            }
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    put(x, out);
                }
                out.push(']');
            }
            _ => out.push_str(&v.to_string()),
        }
    }
    let mut s = String::new();
    put(v, &mut s);
    s
}

/// A short hash of state `v` (16 hex digits).
pub(super) fn hash(v: &Value) -> String {
    use sha2::{Digest, Sha256};
    idn_common::hex::hex(&Sha256::digest(canonical(v).as_bytes())[..8])
}

/// What sync takes along of an item (not where its file sits, nor its times).
pub(super) fn item_json(e: &Entry) -> Value {
    let mut v = json!({"size": e.size, "sha256": e.sha256, "title": e.title, "tags": e.tags,
        "kind": e.kind});
    if let Some(a) = &e.attached_to {
        v["attached_to"] = json!(a);
        v["role"] = json!(e.role);
    }
    if !e.data.is_empty() {
        v["data"] = Value::Object(
            e.data
                .keys()
                .filter_map(|h| Some((h.clone(), e.data_of(h)?)))
                .collect(),
        );
    }
    if let Some(f) = &e.font {
        v["font"] = json!({"family": f.family, "style": f.style, "weight": f.weight});
    }
    v
}

/// What sync takes along of a set: with its entries and folders (by id; an entry
/// without its `rev`, which is each campus's own count) and its layout, where it has any.
pub(super) fn set_json(s: &Set) -> Value {
    let mut v = json!({"name": s.name, "parent": s.parent, "holder": s.holder, "items": s.items,
        "children": s.children, "rights": s.rights.as_ref().map(index::Rights::to_json)});
    if s.entries.is_empty() && s.folders.is_empty() {
        // (Only media items: their order is the layout, as before there were layouts.)
        return v;
    }
    let entries: Map<String, Value> = s
        .entries
        .iter()
        .map(|(id, e)| (id.clone(), entry_json(e)))
        .collect();
    let folders: Map<String, Value> = s
        .folders
        .iter()
        .map(|(id, f)| (id.clone(), f.to_json()))
        .collect();
    v["entries"] = Value::Object(entries);
    v["folders"] = Value::Object(folders);
    v["layout"] = json!(s.layout);
    v["layout_at"] = json!(s.layout_at);
    // (When each thing was put where it is, and each list's order given.)
    v["placed"] = json!(s.placed);
    v["ordered"] = json!(s.ordered);
    v
}

/// What sync takes along of a set's entry: as the API answers it, without what is each
/// campus's own (its `rev`, whether its item is missing here).
pub(super) fn entry_json(e: &index::SetEntry) -> Value {
    let mut v = e.to_json();
    if let Some(m) = v.as_object_mut() {
        m.remove("rev");
        m.remove("missing");
    }
    v
}
