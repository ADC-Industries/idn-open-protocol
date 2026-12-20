//! Set states as this campus shares and holds them: trees, entries, folders, layouts.

use super::*;

/// Top-level set `top` and every set under it, the top first.
pub(super) fn descendants(ix: &Index, top: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut todo = VecDeque::from([top.to_owned()]);
    while let Some(s) = todo.pop_front() {
        let Some(set) = ix.sets.get(&s) else { continue };
        if !seen.insert(s.clone()) {
            continue;
        }
        todo.extend(set.children.iter().cloned());
        out.push(s);
    }
    out
}

/// As [`descendants`], without the sets this campus keeps to itself (kept when another
/// campus deleted them, or left out) and the sets under those.
pub(super) fn synced_sets(ix: &Index, top: &str, l: &Link) -> Vec<String> {
    if l.own.is_empty() && l.out.is_empty() {
        return descendants(ix, top);
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut todo = VecDeque::from([top.to_owned()]);
    while let Some(s) = todo.pop_front() {
        let Some(set) = ix.sets.get(&s) else { continue };
        if l.own.contains_key(&s) || l.out.contains(&s) || !seen.insert(s.clone()) {
            continue;
        }
        todo.extend(set.children.iter().cloned());
        out.push(s);
    }
    out
}

/// Whether set `id` here is one this campus keeps to itself, or under one.
pub(super) fn kept_apart(ix: &Index, l: &Link, id: &str) -> bool {
    let mut at = id;
    for _ in 0..=index::MAX_SET_DEPTH {
        if l.own.contains_key(at) || l.out.contains(at) {
            return true;
        }
        match ix.sets.get(at).and_then(|s| s.parent.as_deref()) {
            Some(p) => at = p,
            None => return false,
        }
    }
    false
}

/// The strings of a JSON list.
pub(super) fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(str::to_owned))
        .collect()
}

/// `id` put into `into` where it stands in `src`: after the nearest one before it there
/// that `into` has, else first.
pub(super) fn put_as_in(src: &[String], id: &str, into: &mut Vec<String>) {
    if into.iter().any(|x| x == id) {
        return;
    }
    let i = src.iter().position(|x| x == id).unwrap_or(src.len());
    let at = src[..i.min(src.len())]
        .iter()
        .rev()
        .find_map(|b| into.iter().position(|x| x == b))
        .map_or(0, |p| p + 1);
    into.insert(at, id.to_owned());
}

/// A set's state `v` given entries, folders and a layout, when it has media items alone.
pub(super) fn with_layout(v: &mut Value, layout_at: &Value) {
    if v["layout"].is_null() {
        v["layout"] = json!(lists(v));
        v["entries"] = json!({});
        v["folders"] = json!({});
        v["layout_at"] = layout_at.clone();
        v["placed"] = json!({});
        v["ordered"] = json!({});
    }
}

/// Entry `id` of set state `from` put into `v`, in the list it is in there (the top's
/// when `v` has no such folder), where it stands there.
pub(super) fn put_entry(v: &mut Value, from: &Value, id: &str) {
    let Some(e) = from["entries"].get(id).cloned() else {
        return;
    };
    with_layout(v, &from["layout_at"]);
    v["entries"][id] = e;
    let src = lists(from);
    let f = list_of(&src, id).unwrap_or("").to_owned();
    let to = if f.is_empty() || v["folders"].get(&f).is_some() {
        f.clone()
    } else {
        String::new()
    };
    let mut list = strs(&v["layout"][&to]);
    put_as_in(src.get(&f).map_or(&[][..], Vec::as_slice), id, &mut list);
    v["layout"][&to] = json!(list);
    if let Some(t) = from["placed"].get(id).filter(|_| v["placed"].is_object()) {
        v["placed"][id] = t.clone();
    }
}

/// Entry `id` taken out of set state `v` (its entries and its layout).
pub(super) fn drop_entry(v: &mut Value, id: &str) {
    if let Some(m) = v["entries"].as_object_mut() {
        m.remove(id);
    }
    if let Some(m) = v["layout"].as_object_mut() {
        for l in m.values_mut().filter_map(Value::as_array_mut) {
            l.retain(|x| x.as_str() != Some(id));
        }
    }
    if let Some(m) = v["placed"].as_object_mut() {
        m.remove(id);
    }
}

/// Media item `id` of set state `from` put into `v` again: among its items, and in the
/// list it is in there (the top's when `v` has no such folder), where it stands there.
pub(super) fn put_media(v: &mut Value, from: &Value, id: &str) {
    let had = strs(&from["items"]);
    let mut items = strs(&v["items"]);
    if !had.iter().any(|x| x == id) || items.iter().any(|x| x == id) {
        return;
    }
    put_as_in(&had, id, &mut items);
    v["items"] = json!(items);
    if v["layout"].is_null() {
        return;
    }
    let src = lists(from);
    let f = list_of(&src, id).unwrap_or("").to_owned();
    let to = if f.is_empty() || v["folders"].get(&f).is_some() {
        f.clone()
    } else {
        String::new()
    };
    let mut list = strs(&v["layout"][&to]);
    put_as_in(src.get(&f).map_or(&[][..], Vec::as_slice), id, &mut list);
    v["layout"][&to] = json!(list);
    if let Some(t) = from["placed"].get(id).filter(|_| v["placed"].is_object()) {
        v["placed"][id] = t.clone();
    }
}

/// Media item `id` taken out of set state `v` (its items and its layout).
pub(super) fn drop_media(v: &mut Value, id: &str) {
    let mut items = strs(&v["items"]);
    items.retain(|x| x != id);
    v["items"] = json!(items);
    if let Some(m) = v["layout"].as_object_mut() {
        for l in m.values_mut().filter_map(Value::as_array_mut) {
            l.retain(|x| x.as_str() != Some(id));
        }
    }
    if let Some(m) = v["placed"].as_object_mut() {
        m.remove(id);
    }
}

/// What a media item taken out of a set at this campus only is kept under in
/// [`Link::left`]: the set and the item (an item can be in several sets).
pub(crate) fn out_key(set: &str, item: &str) -> String {
    format!("{set}/{item}")
}

/// Folder `f` taken out of set state `v`, what it holds put into the list it was in:
/// where `order` (a state that holds them so already) has them, else in the folder's
/// place.
pub(super) fn dissolve(v: &mut Value, f: &str, order: Option<&Value>) {
    if v["folders"].get(f).is_none() {
        return;
    }
    let parent = v["folders"][f]["parent"].as_str().unwrap_or("").to_owned();
    let members = strs(&v["layout"][f]);
    let mut list = strs(&v["layout"][&parent]);
    let at = list.iter().position(|x| x == f).unwrap_or(list.len());
    list.retain(|x| x != f);
    let theirs = order.map(lists).unwrap_or_default();
    let as_there = theirs.get(&parent);
    let mut next = at.min(list.len());
    for m in &members {
        match as_there.filter(|o| o.contains(m)) {
            Some(o) => put_as_in(o, m, &mut list),
            None => {
                list.insert(next.min(list.len()), m.clone());
                next += 1;
            }
        }
        if let Some(t) = order.and_then(|o| o["placed"].get(m)) {
            v["placed"][m.as_str()] = t.clone();
        }
        if v["folders"].get(m).is_some() {
            v["folders"][m.as_str()]["parent"] = if parent.is_empty() {
                Value::Null
            } else {
                json!(parent)
            };
        }
    }
    v["layout"][&parent] = json!(list);
    for k in ["folders", "layout", "placed", "ordered"] {
        if let Some(m) = v[k].as_object_mut() {
            m.remove(f);
        }
    }
}

/// Folder `f` put back into set state `v` as state `src` has it. Of what `src` has in
/// it, the things `v` holds elsewhere for which `pull` says so come into it again, in
/// `src`'s order; the items `back` (taken out of the set with the folder) are in the
/// set and in it again.
pub(super) fn restore(
    v: &mut Value,
    src: &Value,
    f: &str,
    pull: &dyn Fn(&str) -> bool,
    back: &[String],
) {
    if src["folders"].get(f).is_none() || v["folders"].get(f).is_some() {
        return;
    }
    with_layout(v, &src["layout_at"]);
    let mut folder = src["folders"][f].clone();
    let mut parent = folder["parent"].as_str().unwrap_or("").to_owned();
    if !parent.is_empty() && v["folders"].get(&parent).is_none() {
        parent.clear();
        folder["parent"] = Value::Null;
    }
    v["folders"][f] = folder;
    let from = lists(src);
    let mut up = strs(&v["layout"][&parent]);
    let src_parent = src["folders"][f]["parent"].as_str().unwrap_or("");
    put_as_in(
        from.get(src_parent).map_or(&[][..], Vec::as_slice),
        f,
        &mut up,
    );
    v["layout"][&parent] = json!(up);
    let mut items = strs(&v["items"]);
    let mut list: Vec<String> = Vec::new();
    for m in from.get(f).into_iter().flatten() {
        if back.contains(m) && !items.contains(m) {
            put_as_in(&strs(&src["items"]), m, &mut items);
            list.push(m.clone());
            continue;
        }
        let now = lists(v);
        let Some(at) = list_of(&now, m).map(str::to_owned) else {
            continue;
        };
        if at == f || !pull(m) {
            continue;
        }
        let mut l = strs(&v["layout"][&at]);
        l.retain(|x| x != m);
        v["layout"][&at] = json!(l);
        list.push(m.clone());
        if let Some(t) = src["placed"].get(m) {
            v["placed"][m.as_str()] = t.clone();
        }
        if v["folders"].get(m).is_some() {
            v["folders"][m.as_str()]["parent"] = json!(f);
        }
    }
    v["items"] = json!(items);
    v["layout"][f] = json!(list);
    for k in ["placed", "ordered"] {
        if let Some(t) = src[k].get(f) {
            v[k][f] = t.clone();
        }
    }
}

/// The folders `ids` of set state `v`, those nearer the top first.
pub(super) fn top_down(v: &Value, mut ids: Vec<String>) -> Vec<String> {
    let depth = |f: &str| {
        let (mut n, mut at) = (0, f.to_owned());
        while let Some(p) = v["folders"][&at]["parent"].as_str() {
            n += 1;
            at = p.to_owned();
            if n > 64 {
                break;
            }
        }
        n
    };
    ids.sort_by_key(|f| depth(f));
    ids
}

/// What decides, for a folder this campus deleted (deletes staying local) and a thing
/// that was in it, whether the thing is still where the delete put it (so the other
/// campuses keep it in the folder), and which media items left the set with the folder.
pub(super) struct Folders<'a> {
    pub(super) still: &'a dyn Fn(&str, &str) -> bool,
    pub(super) back: &'a dyn Fn(&str) -> Vec<String>,
    /// Whether a media item was taken out of the set at this campus only (the others
    /// keep it in the set, where it was agreed).
    pub(super) took: &'a dyn Fn(&str) -> bool,
}

/// Set state `v` of this campus ([`set_json`]) as the other campuses are to see it,
/// `agreed` being what was last agreed: with what this campus `left` (deleted, deletes
/// staying local) still in it as agreed, and without what is its `own` (kept when another
/// campus deleted it) or left `out` and never shared.
pub(super) fn shared(
    mut v: Value,
    agreed: Option<&Value>,
    left: &dyn Fn(&str) -> bool,
    own: &dyn Fn(&str) -> bool,
    out: &dyn Fn(&str) -> bool,
    folders: &Folders<'_>,
) -> Value {
    // Folders first: one this campus deleted is there as agreed, with what the delete
    // moved out of it; one that is this campus's own is not there, what it holds a
    // level up.
    if let Some(a) = agreed {
        let gone: Vec<String> = a["folders"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .filter(|f| left(f) && v["folders"].get(*f).is_none())
            .cloned()
            .collect();
        for f in top_down(a, gone) {
            restore(
                &mut v,
                a,
                &f,
                &|m| (folders.still)(&f, m),
                &(folders.back)(&f),
            );
        }
    }
    let mine: Vec<String> = v["folders"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
        .filter(|f| own(f))
        .cloned()
        .collect();
    for f in mine {
        dissolve(&mut v, &f, agreed);
    }
    let was = agreed.map(|a| strs(&a["children"])).unwrap_or_default();
    let mut ch = strs(&v["children"]);
    ch.retain(|c| !own(c) && (!out(c) || was.contains(c)));
    for c in &was {
        if left(c) {
            put_as_in(&was, c, &mut ch);
        }
    }
    v["children"] = json!(ch);
    let mine: Vec<String> = v["entries"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
        .filter(|id| own(id))
        .cloned()
        .collect();
    for id in mine {
        drop_entry(&mut v, &id);
    }
    let Some(a) = agreed else {
        return v;
    };
    // (In the order they stand in what was agreed: each finds the one before it.)
    let order = lists(a);
    for id in order.values().flatten() {
        if left(id) && a["entries"].get(id).is_some() && v["entries"].get(id).is_none() {
            put_entry(&mut v, a, id);
        }
    }
    // Media items taken out of the set here only: in it as agreed.
    for id in strs(&a["items"]) {
        if (folders.took)(&id) {
            put_media(&mut v, a, &id);
        }
    }
    v
}

/// Set state `v` as the campuses share it, as this campus is to hold it, `local` being
/// what it holds now: without what it left, and with what is its own or left out as it
/// has them.
pub(super) fn held(mut v: Value, local: Option<&Value>, l: &Link, set: &str) -> Value {
    if l.plain() {
        return v;
    }
    // (Media items taken out of the set here only stay out, unless put in again here.)
    let had = local.map(|s| strs(&s["items"])).unwrap_or_default();
    for i in l.taken_out(set) {
        if !had.contains(&i) {
            drop_media(&mut v, &i);
        }
    }
    let mut ch = strs(&v["children"]);
    ch.retain(|c| !l.left.contains_key(c));
    let here = local.map(|s| strs(&s["children"])).unwrap_or_default();
    for c in &here {
        if l.own.contains_key(c) || l.out.contains(c) {
            put_as_in(&here, c, &mut ch);
        }
    }
    v["children"] = json!(ch);
    // Folders this campus deleted are not here, what they hold a level up (also what
    // the others put into them since); the media items that left the set with one stay
    // out. Folders that are this campus's own are here as it has them.
    loop {
        let f = v["folders"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .find(|f| l.left.contains_key(*f))
            .cloned();
        let Some(f) = f else { break };
        let had = local.map(|s| strs(&s["items"])).unwrap_or_default();
        let out: Vec<String> = strs(&l.left[&f]["out"])
            .into_iter()
            .filter(|i| !had.contains(i))
            .collect();
        dissolve(&mut v, &f, local);
        if !out.is_empty() {
            let mut items = strs(&v["items"]);
            items.retain(|i| !out.contains(i));
            v["items"] = json!(items);
            if let Some(m) = v["layout"].as_object_mut() {
                for list in m.values_mut().filter_map(Value::as_array_mut) {
                    list.retain(|x| x.as_str().is_none_or(|x| !out.iter().any(|o| o == x)));
                }
            }
        }
    }
    if let Some(s) = local {
        let own: Vec<String> = s["folders"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .filter(|f| l.own.contains_key(*f) && v["folders"].get(*f).is_none())
            .cloned()
            .collect();
        for f in top_down(s, own) {
            restore(&mut v, s, &f, &|_| true, &[]);
        }
    }
    let gone: Vec<String> = v["entries"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
        .filter(|id| l.left.contains_key(*id))
        .cloned()
        .collect();
    for id in gone {
        drop_entry(&mut v, &id);
    }
    if let Some(s) = local {
        let order = lists(s);
        for id in order.values().flatten() {
            if l.own.contains_key(id) && s["entries"].get(id).is_some() {
                put_entry(&mut v, s, id);
            }
        }
    }
    v
}

/// This campus's set `s` as the other campuses are to see it ([`shared`]).
pub(super) fn seen(s: &Set, id: &str, l: &Link) -> Value {
    let v = set_json(s);
    if l.plain() {
        return v;
    }
    let at = where_now(&v);
    shared(
        v,
        l.sets.get(id),
        &|x| l.left.contains_key(x),
        &|x| l.own.contains_key(x),
        &|x| l.out.contains(x),
        &Folders {
            still: &|f, m| still_there(l, &at, l.sets.get(id), f, m),
            back: &|f| l.left.get(f).map(|k| strs(&k["out"])).unwrap_or_default(),
            took: &|x| l.took_out(id, x),
        },
    )
}

/// Where each thing of set state `v` is now: the list it is in and when it was put
/// there.
pub(super) fn where_now(v: &Value) -> BTreeMap<String, Value> {
    lists(v)
        .into_iter()
        .flat_map(|(list, ids)| {
            ids.into_iter()
                .map(move |id| (id, list.clone()))
                .collect::<Vec<_>>()
        })
        .map(|(id, list)| {
            let t = v["placed"][&id].clone();
            (id, json!([list, t]))
        })
        .collect()
}

/// Whether thing `m`, in folder `f` when this campus deleted the folder, is still where
/// the delete put it (`at`: where each thing is now): not put anywhere by hand since.
/// One the other campuses put into the folder later (`agreed`: the set as last agreed)
/// counts while it is as it came.
pub(super) fn still_there(
    l: &Link,
    at: &BTreeMap<String, Value>,
    agreed: Option<&Value>,
    f: &str,
    m: &str,
) -> bool {
    let Some(kept) = l.left.get(f) else {
        return false;
    };
    match &kept["members"][m] {
        Value::Null => {
            let came = agreed.map_or(&Value::Null, |a| &a["placed"][m]);
            at.get(m).is_some_and(|w| &w[1] == came)
        }
        w => at.get(m) == Some(w),
    }
}
