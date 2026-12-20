//! What this campus sends of a synced set.

use super::*;

/// The items in sets `sets` (through their aliases; those in the trash left out), with
/// the items attached to them. Never a recording or an export (nor, through one, what is
/// attached to it): those stay at their campus ([`Entry::local_only`]).
pub(super) fn link_items(ix: &Index, sets: &[String]) -> BTreeSet<String> {
    let travels = |id: &str| ix.items.get(id).is_some_and(|e| !e.local_only());
    let mut out = BTreeSet::new();
    for s in sets {
        let Some(set) = ix.sets.get(s) else { continue };
        // (Its media items, and the items its entries have as their content.)
        for id in set
            .items
            .iter()
            .chain(set.entries.values().filter_map(|e| e.item.as_ref()))
        {
            let id = ix.resolve(id);
            if travels(id) {
                out.insert(id.to_owned());
                for (a, _) in ix.attachments_of(id) {
                    if travels(&a) {
                        out.insert(a);
                    }
                }
            }
        }
    }
    out
}

/// What this campus sends of one synced set.
#[derive(Default)]
pub(super) struct Out {
    pub(super) records: Vec<Value>,
    /// The items' and sets' states agreed once sent (`None`: no longer synced).
    pub(super) base: Vec<(String, Option<String>)>,
    pub(super) sets: Vec<(String, Option<Value>)>,
    /// What this campus says of itself, when it changed (with its hash).
    pub(super) about: Option<(String, Value)>,
    /// What this campus deleted, deletes staying local: each with what is kept of it
    /// ([`Link::left`]) and, for an item or a set, as it was (to take it again from).
    pub(super) left: Vec<(String, Value, Option<Value>)>,
    /// How many of the link's notes went along.
    pub(super) notes: usize,
    /// The asks for a whole set answered ([`Link::answered`]).
    pub(super) answered: Vec<String>,
    /// The deletes this pass saw marked for every campus or with who made them
    /// ([`Link::ev`], [`Link::del`]): forgotten once it is sent.
    pub(super) said: Vec<String>,
}

/// What changed in synced set `top` since it was last agreed.
pub(super) fn outgoing(ix: &Index, top: &str, l: &Link, st: &State) -> Out {
    let mut out = Out::default();
    let Some(top_set) = ix.sets.get(top) else {
        return out;
    };
    let folder = top_set.name.clone();
    let at = now_ms();
    out.records.extend(l.notes.iter().cloned());
    out.notes = l.notes.len();
    out.said = l.ev.iter().chain(l.del.keys()).cloned().collect();
    let sets = synced_sets(ix, top, l);
    // (Sets under the top deleted here, deletes staying local: left, as said below.)
    let sets_gone: Vec<&String> = l
        .sets
        .keys()
        .filter(|s| l.local && !ix.sets.contains_key(*s) && !l.ev.contains(*s))
        .collect();
    for s in &sets {
        let set = &ix.sets[s];
        let agreed = l.sets.get(s);
        // (A large set found as agreed before, nothing of it or of the link changed
        // since: nothing to send.)
        let large = set.items.len() + set.entries.len() >= SAME_FROM;
        if large
            && sets_gone.is_empty()
            && l.ev.is_empty()
            && l.same
                .borrow()
                .get(s)
                .is_some_and(|(t, was)| *t == l.turn && was == set)
        {
            continue;
        }
        // Entries deleted here since, deletes staying local: left, the others keep
        // theirs. (The second of an entry kept twice goes everywhere: a choice made.)
        let mut gone: Vec<&String> = Vec::new();
        if l.local {
            let was = agreed.and_then(|a| a["entries"].as_object());
            for (id, e) in was.into_iter().flatten() {
                if !set.entries.contains_key(id)
                    && e["conflict_of"].is_null()
                    && !l.left.contains_key(id)
                    && !l.own.contains_key(id)
                    && !l.ev.contains(id)
                {
                    gone.push(id);
                    let (by, at) = l.who_deleted(ix, id, at);
                    out.records.push(
                        json!({"k": "let_go", "id": id, "what": "entry", "at": at, "by": by}),
                    );
                    out.left.push((
                        id.clone(),
                        json!({"what": "entry", "name": e["name"], "at": at, "by": by, "set": s}),
                        None,
                    ));
                }
            }
        }
        // Folders deleted here since, deletes staying local: left too, the others keep
        // each with what it holds. Kept with it: where the delete put what it held
        // (a thing put elsewhere by hand later travels), and the media items that left
        // the set with it.
        let mine = set_json(set);
        let at_now = where_now(&mine);
        let mut fresh: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if l.local {
            let was = agreed.and_then(|a| a["folders"].as_object());
            for (f, fv) in was.into_iter().flatten() {
                if set.folders.contains_key(f)
                    || l.left.contains_key(f)
                    || l.own.contains_key(f)
                    || l.ev.contains(f)
                {
                    continue;
                }
                let a = agreed.expect("has folders");
                let held = strs(&a["layout"][f]);
                let members: Map<String, Value> = held
                    .iter()
                    .filter_map(|m| Some((m.clone(), at_now.get(m)?.clone())))
                    .collect();
                let had = strs(&a["items"]);
                let back: Vec<String> = held
                    .iter()
                    .filter(|m| had.contains(m) && !set.items.contains(m))
                    .cloned()
                    .collect();
                gone.push(f);
                let (by, at) = l.who_deleted(ix, f, at);
                out.records
                    .push(json!({"k": "let_go", "id": f, "what": "folder", "at": at, "by": by}));
                out.left.push((
                    f.clone(),
                    json!({"what": "folder", "name": fv["name"], "at": at, "by": by, "set": s,
                        "members": members, "out": back}),
                    None,
                ));
                fresh.insert(f.clone(), back);
            }
        }
        // Media items taken out of the set here since, deletes staying local: out here
        // only, the others keep them in theirs. (Not one that left with a folder, one
        // merged into another, or one taken out for every campus.)
        let mut took: Vec<String> = Vec::new();
        if l.local
            && let Some(a) = agreed
        {
            let with_folder: Vec<String> = fresh
                .values()
                .flatten()
                .cloned()
                .chain(
                    l.left
                        .values()
                        .filter(|k| k["what"] == "folder" && k["set"] == s.as_str())
                        .flat_map(|k| strs(&k["out"])),
                )
                .collect();
            for id in strs(&a["items"]) {
                let key = out_key(s, &id);
                let e = ix
                    .items
                    .get(&id)
                    .or_else(|| ix.trash.get(&id).map(|t| &t.entry));
                let Some(e) = e else { continue };
                if set.items.iter().any(|x| ix.resolve(x) == id)
                    || ix.aliases.contains_key(&id)
                    || l.left.contains_key(&key)
                    || l.ev.contains(&key)
                    || with_folder.contains(&id)
                {
                    continue;
                }
                let name = e.path.rsplit('/').next().unwrap_or(&e.path);
                // (Who took it out and when, as said with the call.)
                let (by, at) = l.who_deleted(ix, &key, at);
                out.left.push((
                    key,
                    json!({"what": "set_item", "name": name, "at": at, "by": by, "set": s,
                        "item": id}),
                    None,
                ));
                took.push(id);
            }
        }
        let j = if gone.is_empty() && sets_gone.is_empty() && took.is_empty() {
            seen(set, s, l)
        } else {
            shared(
                mine,
                agreed,
                &|x| {
                    l.left.contains_key(x)
                        || gone.iter().any(|g| *g == x)
                        || sets_gone.iter().any(|g| *g == x)
                },
                &|x| l.own.contains_key(x),
                &|x| l.out.contains(x),
                &Folders {
                    still: &|f, m| fresh.contains_key(f) || still_there(l, &at_now, agreed, f, m),
                    back: &|f| match fresh.get(f) {
                        Some(b) => b.clone(),
                        None => l.left.get(f).map(|k| strs(&k["out"])).unwrap_or_default(),
                    },
                    took: &|x| l.took_out(s, x) || took.iter().any(|t| t == x),
                },
            )
        };
        if agreed != Some(&j) {
            let mut r = json!({"k": "set", "id": s, "was": agreed.map(hash)});
            // A large set goes as what changed, when that is much less than all of it
            // (a campus that can't make the set of that asks for it whole).
            let size = encode(&j).len();
            let d = agreed
                .filter(|_| size > WHOLE_UNDER)
                .map(|a| changes(a, &j))
                .filter(|d| encode(d).len() < size / 2);
            match d {
                Some(d) => {
                    r["d"] = d;
                    r["h"] = json!(hash(&j));
                }
                None => r["now"] = j.clone(),
            }
            // What was deleted here for every campus, of what the set held.
            let ev: Vec<&String> =
                l.ev.iter()
                    .filter(|x| {
                        agreed.is_some_and(|a| {
                            a["entries"].get(*x).is_some() || a["folders"].get(*x).is_some()
                        })
                    })
                    .collect();
            if !ev.is_empty() {
                r["ev"] = json!(ev);
            }
            // Who deleted each entry and folder of it that went (not one let go of), and
            // when: `{id: {"by", "at"}}`.
            let del: Map<String, Value> = l
                .del
                .iter()
                .filter(|(x, _)| {
                    agreed.is_some_and(|a| {
                        a["entries"].get(*x).is_some() || a["folders"].get(*x).is_some()
                    }) && !set.entries.contains_key(*x)
                        && !set.folders.contains_key(*x)
                        && !gone.iter().any(|g| g == x)
                })
                .map(|(x, d)| (x.clone(), d.clone()))
                .collect();
            if !del.is_empty() {
                r["del"] = Value::Object(del);
            }
            out.records.push(r);
            out.sets.push((s.clone(), Some(j)));
        } else if large && sets_gone.is_empty() && gone.is_empty() {
            l.same.borrow_mut().insert(s.clone(), (l.turn, set.clone()));
        }
    }
    for (s, was) in &l.sets {
        if sets.contains(s) {
            continue;
        }
        // (One kept apart here stays as it was agreed: nothing said of it.)
        if ix.sets.contains_key(s) && kept_apart(ix, l, s) {
            continue;
        }
        if l.local && !ix.sets.contains_key(s) && !l.ev.contains(s) {
            // Deleted here, deletes staying local: the others keep theirs.
            let (by, at) = l.who_deleted(ix, s, at);
            out.records
                .push(json!({"k": "let_go", "id": s, "what": "set", "at": at, "by": by}));
            out.left.push((
                s.clone(),
                json!({"what": "set", "name": was["name"], "at": at, "by": by}),
                Some(json!({"k": "set", "id": s, "now": was})),
            ));
        } else {
            let (by, at) = l.who_deleted(ix, s, at);
            let mut r = json!({"k": "set_gone", "id": s, "was": hash(was), "at": at, "by": by});
            if l.ev.contains(s) {
                r["ev"] = json!(true);
            }
            out.records.push(r);
        }
        out.sets.push((s.clone(), None));
    }
    // A campus that couldn't make a set of what changed is sent it whole, as agreed
    // here, once.
    for (c, a) in &l.far {
        for (s, h) in a["need"].as_object().into_iter().flatten() {
            let key = format!("{c}/{s}/{}", h.as_str().unwrap_or(""));
            if l.answered.contains(&key) || out.sets.iter().any(|(x, _)| x == s) {
                continue;
            }
            if let Some(now) = l.sets.get(s) {
                out.records
                    .push(json!({"k": "set", "id": s, "now": now, "again": true}));
                out.answered.push(key);
            }
        }
    }
    let mut items = link_items(ix, &sets);
    // (A media item taken out of a set here only is still shared: its changes go and
    // come as before.)
    let out_here = l
        .left
        .values()
        .chain(out.left.iter().map(|(_, k, _)| k))
        .filter(|k| k["what"] == "set_item" && sets.iter().any(|s| k["set"] == s.as_str()))
        .filter_map(|k| k["item"].as_str())
        .filter(|i| ix.items.get(*i).is_some_and(|e| !e.local_only()));
    items.extend(out_here.map(str::to_owned));
    // (The items of sets left out here: not said to have left.)
    let apart: BTreeSet<String> = if l.out.is_empty() {
        BTreeSet::new()
    } else {
        let all = descendants(ix, top);
        let out_sets: Vec<String> = all
            .into_iter()
            .filter(|s| !sets.contains(s) && !l.own.contains_key(s))
            .collect();
        link_items(ix, &out_sets)
    };
    for id in &items {
        let e = &ix.items[id];
        // (Not yet hashed, its bytes on their way in, or waiting for a choice: later.
        // One kept when another campus deleted it is this campus's own; one put back
        // from the trash is taken again first.)
        if e.sha256.is_none()
            || l.fetch.contains_key(id)
            || l.choices.contains_key(id)
            || l.own.contains_key(id)
            || l.left.contains_key(id)
        {
            continue;
        }
        let j = item_json(e);
        let h = hash(&j);
        if l.base.get(id) != Some(&h) {
            let name = e.path.rsplit('/').next().unwrap_or(&e.path);
            let mut r = json!({"k": "item", "id": id, "was": l.base.get(id), "now": j,
                "name": name, "folder": folder});
            // (A choice made here: said, so a campus that chose otherwise at once sees it.)
            if l.chose.get(id).is_some_and(|c| c["kept"] == h.as_str()) {
                r["chose"] = json!(true);
            }
            out.records.push(r);
            out.base.push((id.clone(), Some(h)));
        }
    }
    for (id, was) in &l.base {
        if items.contains(id) || apart.contains(id) {
            continue;
        }
        if let Some(to) = ix.aliases.get(id) {
            out.records
                .push(json!({"k": "alias", "id": id, "from": id, "to": to}));
        } else if ix.trash.contains_key(id) || !ix.items.contains_key(id) {
            if l.local && !l.ev.contains(id) {
                // Deleted here, deletes staying local: the others keep theirs.
                let t = ix.trash.get(id).map(|t| &t.entry);
                let name = t.map(|e| e.path.rsplit('/').next().unwrap_or(&e.path).to_owned());
                let (by, at) = l.who_deleted(ix, id, at);
                out.records
                    .push(json!({"k": "let_go", "id": id, "what": "item", "at": at, "by": by}));
                out.left.push((
                    id.clone(),
                    json!({"what": "item", "name": name, "at": at, "by": by}),
                    t.map(|e| {
                        json!({"k": "item", "id": id, "now": item_json(e), "name": name,
                            "folder": folder})
                    }),
                ));
            } else {
                let (by, at) = l.who_deleted(ix, id, at);
                let mut r = json!({"k": "item_gone", "id": id, "was": was, "at": at, "by": by});
                if l.ev.contains(id) {
                    r["ev"] = json!(true);
                }
                out.records.push(r);
            }
        } else {
            out.records.push(json!({"k": "item_left", "id": id}));
        }
        out.base.push((id.clone(), None));
    }
    let marks: Map<String, Value> = ix
        .marks
        .iter()
        .filter_map(|(h, ids)| {
            let ids: Vec<&String> = ids.iter().filter(|i| items.contains(*i)).collect();
            (!ids.is_empty()).then(|| (h.clone(), json!(ids)))
        })
        .collect();
    let mut about = json!({"name": st.name, "set": folder, "marks": marks});
    // Files this campus waits for that the place hasn't got: the campus that has one
    // sends it.
    let wants: Vec<&String> = l.missing.iter().take(MAX_WANTS).collect();
    if !wants.is_empty() {
        about["wants"] = json!(wants);
    }
    // Sets this campus must be sent whole (it couldn't make them of what changed).
    if !l.need.is_empty() {
        about["need"] = json!(l.need);
    }
    let h = hash(&about);
    if h != l.told {
        out.about = Some((h, about));
    }
    out
}
