//! Three-way merges of set states.

use super::*;

/// Where two versions of a set started from, when that isn't known: `b`'s fields, and the
/// items and child sets both have (none taken as removed).
pub(super) fn common(a: &Value, b: &Value) -> Value {
    let mut out = b.clone();
    for k in ["items", "children"] {
        let mine: Vec<&Value> = a[k]
            .as_array()
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        let both: Vec<Value> = b[k]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|x| mine.contains(x))
            .cloned()
            .collect();
        out[k] = Value::Array(both);
    }
    for k in ["name", "parent", "holder", "rights"] {
        if a[k] != b[k] {
            out[k] = Value::Null;
        }
    }
    // Entries and folders: those both have alike. The layout: what both have in a list.
    for k in ["entries", "folders"] {
        let both: Map<String, Value> = b[k]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(id, x)| a[k].get(id.as_str()) == Some(*x))
            .map(|(id, x)| (id.clone(), x.clone()))
            .collect();
        if !a[k].is_null() || !b[k].is_null() {
            out[k] = Value::Object(both);
        }
    }
    if !b["layout"].is_null() {
        let mine = placed(a);
        let mut layout = lists(b);
        for l in layout.values_mut() {
            l.retain(|x| mine.contains(x));
        }
        out["layout"] = json!(layout);
        out["layout_at"] = json!(0);
        out["placed"] = json!({});
        out["ordered"] = json!({});
    }
    out
}

/// Times by id, as a set's state carries them (`placed`, `ordered`).
pub(super) fn times(v: &Value) -> BTreeMap<String, u64> {
    v.as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.is_empty() || index::is_id(k))
        .filter_map(|(k, t)| Some((k.clone(), t.as_u64()?)))
        .collect()
}

/// A set's layout as sync carries it: its lists by folder (`""`: its top). One without
/// (media items alone): its items as its top's list.
pub(super) fn lists(v: &Value) -> BTreeMap<String, Vec<String>> {
    let ids = |l: &Value| -> Vec<String> {
        l.as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect()
    };
    match v["layout"].as_object() {
        Some(m) => m.iter().map(|(k, l)| (k.clone(), ids(l))).collect(),
        None => [(String::new(), ids(&v["items"]))].into(),
    }
}

/// Every id a set's layout places.
pub(super) fn placed(v: &Value) -> BTreeSet<String> {
    lists(v).into_values().flatten().collect()
}

/// The folder (`""`: the top) whose list of `layout` holds `id`.
pub(super) fn list_of<'a>(layout: &'a BTreeMap<String, Vec<String>>, id: &str) -> Option<&'a str> {
    layout
        .iter()
        .find(|(_, l)| l.iter().any(|x| x == id))
        .map(|(k, _)| k.as_str())
}

/// Whether two entries as sync takes them along are alike but for their `changed` (the
/// time each campus stamped on its change).
pub(super) fn alike(a: &Value, b: &Value) -> bool {
    let (Some(x), Some(y)) = (a.as_object(), b.as_object()) else {
        return a == b;
    };
    let n = |m: &Map<String, Value>| m.len() - usize::from(m.contains_key("changed"));
    n(x) == n(y) && x.iter().all(|(k, v)| k == "changed" || y.get(k) == Some(v))
}

/// The entries of `mine` and `theirs` as one, from where both started (`base`): one that
/// only one side changed, added or took away is as that side has it. One both changed,
/// each its own way, is kept twice: `theirs` under its id, `mine` beside it under an id
/// made from both (the same at every campus), saying whose second it is (`conflict_of`).
/// One a side took away and the other changed stays, as changed. One both changed the same
/// way is kept once, with the later `changed`; the times never make a second nor its id.
/// The merged entries, and the seconds made (each with the entry it stands beside).
pub(super) fn merge_entries(
    base: &Value,
    mine: &Value,
    theirs: &Value,
) -> (Map<String, Value>, Vec<(String, String)>) {
    use sha2::{Digest, Sha256};
    let ids: BTreeSet<&String> = [base, mine, theirs]
        .iter()
        .filter_map(|v| v["entries"].as_object())
        .flat_map(|m| m.keys())
        .collect();
    let mut out = Map::new();
    let mut seconds = Vec::new();
    // (When the choice that last settled entry `first` in set state `v` was made; 0 never.)
    let chose = |v: &Value, first: &str| v["entries"][first]["chosen_at"].as_u64().unwrap_or(0);
    // Whether second `e`, which side `has` holds and the other never had, was settled by a
    // choice the other side made since: of its first there, a newer one.
    let settled = |e: &Value, has: &Value, other: &Value| {
        e["conflict_of"]
            .as_str()
            .is_some_and(|f| chose(other, f) > chose(has, f))
    };
    for id in ids {
        let of = |v: &Value| v["entries"].get(id.as_str()).cloned();
        let (b, m, t) = (of(base), of(mine), of(theirs));
        // A second one side holds and neither held when both last agreed (it came to one
        // side by a merge, or the choice was made before the pair was agreed), settled by
        // a choice at the other side: gone, as the choice says.
        if b.is_none() {
            match (&m, &t) {
                (Some(e), None) if settled(e, mine, theirs) => continue,
                (None, Some(e)) if settled(e, theirs, mine) => continue,
                _ => {}
            }
        }
        let chosen = |e: &Option<Value>| {
            e.as_ref()
                .map_or(0, |e| e["chosen_at"].as_u64().unwrap_or(0))
        };
        // (Alike but for when each was changed: the same change made at two campuses is
        // one change, kept at the later of its two times.)
        let same = |x: &Option<Value>, y: &Option<Value>| match (x, y) {
            (Some(x), Some(y)) => alike(x, y),
            (x, y) => x.is_none() && y.is_none(),
        };
        let time = |e: &Option<Value>| e.as_ref().map_or(0, |e| e["changed"].as_u64().unwrap_or(0));
        let one = if same(&m, &t) {
            let at = time(&m).max(time(&t));
            t.map(|mut e| {
                if at != 0 {
                    e["changed"] = json!(at);
                }
                e
            })
        } else if same(&m, &b) {
            t
        } else if same(&t, &b) {
            m
        } else if chosen(&m) != chosen(&t) && m.is_some() && t.is_some() {
            // (A choice between two made at one campus, or at both: the newer holds.)
            if chosen(&m) > chosen(&t) { m } else { t }
        } else {
            match (m, t) {
                (Some(m), Some(t)) => {
                    // (Made from the content only, never the time a campus stamped on it.)
                    let mut plain = m.clone();
                    if let Some(p) = plain.as_object_mut() {
                        p.remove("changed");
                    }
                    let second = idn_common::hex::hex(
                        &Sha256::digest(format!("{id}{}", canonical(&plain)).as_bytes())[..8],
                    );
                    let mut m = m;
                    m["id"] = json!(second);
                    m["conflict_of"] = json!(id);
                    out.insert(second.clone(), m);
                    seconds.push((second, id.clone()));
                    Some(t)
                }
                (m, t) => m.or(t),
            }
        };
        if let Some(e) = one {
            out.insert(id.clone(), e);
        }
    }
    (out, seconds)
}

/// The folders and layout of `mine` and `theirs` as one, thing by thing, for the entries
/// and items `out` holds: a folder both have is as the side that changed it last has it;
/// one a side took away since `base` stays away unless the other changed it or put
/// something in it since. Each thing is in the list the side that put it last has it in
/// (the top when that folder is gone); two moves that would put a folder under itself:
/// the older undone. Each list's order is the one given last, what it doesn't name
/// following in the other side's order. `theirs` holds where both are as new. Into `out`
/// (`folders`, `layout`, `placed`, `ordered`, `layout_at`).
pub(super) fn merge_layout(out: &mut Value, base: &Value, mine: &Value, theirs: &Value) {
    let at = |v: &Value| v["layout_at"].as_u64().unwrap_or(0);
    let time = |v: &Value, k: &str, id: &str| v[k][id].as_u64().unwrap_or_else(|| at(v));
    let changed = |v: &Value, id: &str| {
        v["folders"][id]["changed"]
            .as_u64()
            .unwrap_or_else(|| at(v))
    };
    let folder = |v: &Value, id: &str| v["folders"].get(id).filter(|f| f.is_object()).cloned();
    let (lm, lt, lb) = (lists(mine), lists(theirs), lists(base));

    // The folders.
    let ids: BTreeSet<String> = [mine, theirs]
        .iter()
        .filter_map(|v| v["folders"].as_object())
        .flat_map(|m| m.keys().cloned())
        .collect();
    let mut folders: Map<String, Value> = Map::new();
    for id in &ids {
        let one = match (folder(mine, id), folder(theirs, id)) {
            (Some(m), Some(t)) => Some(if changed(mine, id) > changed(theirs, id) {
                m
            } else {
                t
            }),
            (m, t) => {
                let (has, v, l) = if m.is_some() {
                    (m, mine, &lm)
                } else {
                    (t, theirs, &lt)
                };
                // (One the other side took away: kept only when changed, or given
                // something, since both agreed.)
                let was = folder(base, id);
                let same = |a: &Option<Value>, b: &Option<Value>| {
                    let f = |x: &Option<Value>| {
                        x.as_ref().map(|x| (x["name"].clone(), x["data"].clone()))
                    };
                    f(a) == f(b)
                };
                let given = l.get(id).is_some_and(|now| {
                    now.iter()
                        .any(|x| !lb.get(id).is_some_and(|b| b.contains(x)))
                });
                (was.is_none()
                    || !same(&has, &was)
                    || given
                    || time(v, "placed", id) > time(base, "placed", id))
                .then_some(has)
                .flatten()
            }
        };
        if let Some(f) = one {
            folders.insert(id.clone(), f);
        }
    }

    // Where each thing is: the entries and items of the merged set, and its folders.
    let things: Vec<String> = out["entries"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys().cloned())
        .chain(strs(&out["items"]))
        .chain(folders.keys().cloned())
        .collect();
    let mut place: BTreeMap<String, (String, u64)> = BTreeMap::new();
    for id in &things {
        let (m, t) = (list_of(&lm, id), list_of(&lt, id));
        let (to, when) = match (m, t) {
            (Some(m), Some(t)) if m == t => {
                (t, time(mine, "placed", id).max(time(theirs, "placed", id)))
            }
            (Some(m), Some(t)) => {
                if time(mine, "placed", id) > time(theirs, "placed", id) {
                    (m, time(mine, "placed", id))
                } else {
                    (t, time(theirs, "placed", id))
                }
            }
            (Some(m), None) => (m, time(mine, "placed", id)),
            (None, Some(t)) => (t, time(theirs, "placed", id)),
            (None, None) => ("", at(mine).max(at(theirs))),
        };
        let to = if to.is_empty() || (folders.contains_key(to) && to != id) {
            to
        } else {
            ""
        };
        place.insert(id.clone(), (to.to_owned(), when));
    }
    // A folder under itself: of the moves that make the ring, the oldest undone (back
    // where it was, or to the top).
    for _ in 0..=index::MAX_SET_FOLDERS {
        let ring = folders.keys().find_map(|f| {
            let mut seen = vec![f.clone()];
            let mut cur = place.get(f)?.0.clone();
            while !cur.is_empty() {
                if cur == *f {
                    return Some(seen);
                }
                if seen.contains(&cur) || seen.len() > index::MAX_SET_FOLDERS {
                    return None;
                }
                seen.push(cur.clone());
                cur = place.get(&cur)?.0.clone();
            }
            None
        });
        let Some(ring) = ring else { break };
        let oldest = ring
            .iter()
            .min_by_key(|f| (place[*f].1, (*f).clone()))
            .expect("not empty")
            .clone();
        let back = list_of(&lb, &oldest)
            .filter(|b| folders.contains_key(*b) && !ring.iter().any(|r| r == b))
            .unwrap_or("")
            .to_owned();
        place.get_mut(&oldest).expect("placed").0 = back;
    }

    // Each list's order.
    let mut layout: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut ordered: BTreeMap<String, u64> = BTreeMap::new();
    let empty: Vec<String> = Vec::new();
    for list in std::iter::once(String::new()).chain(folders.keys().cloned()) {
        let mut members: BTreeSet<&String> = place
            .iter()
            .filter(|(_, (to, _))| *to == list)
            .map(|(id, _)| id)
            .collect();
        let (m, t) = (lm.get(&list), lt.get(&list));
        let (tm, tt) = (time(mine, "ordered", &list), time(theirs, "ordered", &list));
        let (first, then, when) = match (m, t) {
            (Some(m), Some(t)) if tm > tt => (m, t, tm),
            (Some(m), Some(t)) => (t, m, tt.max(if m == t { tm } else { 0 })),
            (Some(m), None) => (m, &empty, tm),
            (None, Some(t)) => (t, &empty, tt),
            (None, None) => (&empty, &empty, at(mine).max(at(theirs))),
        };
        let mut l: Vec<String> = Vec::with_capacity(members.len());
        for id in first.iter().chain(then) {
            if members.remove(id) {
                l.push(id.clone());
            }
        }
        l.extend(members.into_iter().cloned());
        layout.insert(list.clone(), l);
        ordered.insert(list, when);
    }
    for (id, f) in &mut folders {
        let to = &place[id].0;
        f["parent"] = if to.is_empty() {
            Value::Null
        } else {
            json!(to)
        };
    }
    let placed: BTreeMap<&String, u64> = place.iter().map(|(id, (_, t))| (id, *t)).collect();
    let newest = placed
        .values()
        .chain(ordered.values())
        .copied()
        .chain(folders.values().filter_map(|f| f["changed"].as_u64()))
        .chain([at(mine), at(theirs)])
        .max()
        .unwrap_or(0);
    out["folders"] = Value::Object(folders);
    out["layout"] = json!(layout);
    out["placed"] = json!(placed);
    out["ordered"] = json!(ordered);
    out["layout_at"] = json!(newest);
}

/// Set `theirs` with what this campus changed since `base` (`mine`): its name and place
/// if changed here, items and child sets added here added, removed here removed.
pub(super) fn merge_sets(base: &Value, mine: &Value, theirs: &Value) -> Value {
    let list = |v: &Value, k: &str| -> Vec<String> {
        v[k].as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect()
    };
    let mut out = theirs.clone();
    for k in ["name", "parent", "holder", "rights"] {
        if mine[k] != base[k] {
            out[k] = mine[k].clone();
        }
    }
    for k in ["items", "children"] {
        let (b, m, mut t) = (list(base, k), list(mine, k), list(theirs, k));
        t.retain(|x| !(b.contains(x) && !m.contains(x)));
        for x in m {
            if !b.contains(&x) && !t.contains(&x) {
                t.push(x);
            }
        }
        out[k] = json!(t);
    }
    if [base, mine, theirs]
        .iter()
        .all(|v| v["entries"].is_null() && v["folders"].is_null())
    {
        // (Media items alone, on every side: as sets always merged.)
        return out;
    }
    let (entries, seconds) = merge_entries(base, mine, theirs);
    out["entries"] = Value::Object(entries);
    merge_layout(&mut out, base, mine, theirs);
    // An entry kept twice: its second right after it, wherever it stands.
    if let Some(layout) = out["layout"].as_object_mut() {
        for (second, of) in seconds {
            for l in layout.values_mut().filter_map(Value::as_array_mut) {
                l.retain(|x| x.as_str() != Some(&second));
            }
            let at = layout
                .values_mut()
                .filter_map(Value::as_array_mut)
                .find_map(|l| {
                    let i = l.iter().position(|x| x.as_str() == Some(&of))?;
                    Some((l, i))
                });
            match at {
                Some((l, i)) => l.insert(i + 1, json!(second)),
                None => {
                    if let Some(top) = layout
                        .entry(String::new())
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                    {
                        top.push(json!(second));
                    }
                }
            }
        }
    }
    out
}
