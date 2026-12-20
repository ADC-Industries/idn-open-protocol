//! Taking in what the other campuses sent.

use super::*;

/// One campus's part of [`Incoming`]: its id, its changes in order, its last batch read,
/// and what it says of itself.
pub(super) type FromCampus = (String, VecDeque<Value>, Option<u64>, Option<Value>);

/// What the other campuses sent for one synced set.
#[derive(Default)]
pub(super) struct Incoming {
    pub(super) campuses: Vec<FromCampus>,
    /// Their `seen` read this pass (Unix ms, each campus's clock; `None`: no file).
    pub(super) seen: Vec<(String, Option<u64>)>,
    /// This campus's own `seen` written this pass.
    pub(super) seen_put: bool,
}

/// Takes in what came for synced set `top`. A change made against a state this campus
/// hasn't seen yet waits while another campus's changes that may bring it are taken in;
/// what is left then is a choice to make. Whether the index changed.
pub(super) fn take_in(ix: &mut Index, top: &str, me: &str, l: &mut Link, inc: Incoming) -> bool {
    let mut changed = false;
    let mut queues: Vec<(String, VecDeque<Value>)> = Vec::new();
    if inc.campuses.iter().any(|(_, recs, ..)| !recs.is_empty()) {
        l.turn += 1;
    }
    for (c, recs, last, about) in inc.campuses {
        if let Some(n) = last {
            l.read.insert(c.clone(), n);
        }
        if let Some(a) = about {
            l.far.insert(c.clone(), a);
        }
        queues.push((c, recs));
    }
    loop {
        let mut moved = false;
        for (c, q) in &mut queues {
            while let Some(r) = q.front() {
                // (A set's change with the whole set in it; one that can't be made
                // here is passed over, the set asked for whole.)
                let Some(r) = whole(l, r) else {
                    q.pop_front();
                    moved = true;
                    continue;
                };
                match take_one(ix, top, me, l, c, &r, false) {
                    Some(ch) => {
                        changed |= ch;
                        q.pop_front();
                        moved = true;
                    }
                    None => break,
                }
            }
        }
        if moved {
            continue;
        }
        // Each queue stuck on a change no other brings: a choice.
        let Some((c, q)) = queues.iter_mut().find(|(_, q)| !q.is_empty()) else {
            break;
        };
        let r = q.pop_front().expect("not empty");
        if let Some(r) = whole(l, &r) {
            changed |= take_one(ix, top, me, l, c, &r, true).unwrap_or(false);
        }
    }
    changed
}

/// Takes in one change from campus `from`; `None`: it waits (made against a state not
/// seen here, and not `force`d). Whether the index changed.
pub(super) fn take_one(
    ix: &mut Index,
    top: &str,
    me: &str,
    l: &mut Link,
    from: &str,
    r: &Value,
    force: bool,
) -> Option<bool> {
    let id = r["id"].as_str().unwrap_or("").to_owned();
    // (Ids and SHA-256s name files here: one that isn't one, from whoever can write to the
    // place, is passed over.)
    if !index::is_id(&id) {
        return Some(false);
    }
    let park = |l: &mut Link| {
        l.parked.insert(id.clone(), json!({"from": from, "r": r}));
        Some(false)
    };
    // A delete made for every campus, and taken as one here.
    let everywhere = r["ev"] == true && !l.refuse;
    let by = |l: &Link| {
        let name = l.far.get(from).map_or(Value::Null, |a| a["name"].clone());
        json!({"campus": from, "name": name})
    };
    match r["k"].as_str().unwrap_or("") {
        // Another campus no longer has it (deletes staying local there): said, kept here.
        "let_go" => {
            l.mark_gone(&id, from, Gone::of(r, kept::LET_GO));
            said_gone(ix, l, &id);
            Some(true)
        }
        // …and has it again.
        "back" => {
            let had = l
                .gone
                .get_mut(&id)
                .is_some_and(|g| g.remove(from).is_some());
            if l.gone.get(&id).is_some_and(BTreeMap::is_empty) {
                l.gone.remove(&id);
            }
            if had {
                said_gone(ix, l, &id);
            }
            Some(had)
        }
        "item" if l.own.contains_key(&id) => Some(false),
        // (Left here: the others' changes wait until it is taken again. So does a change
        // to an item only in sets not taken here now.)
        "item" if l.left.contains_key(&id) => park(l),
        "item" if !l.plain() && !taken_here(ix, top, l, &id, &r["now"]) => park(l),
        "set" if l.own.contains_key(&id) => Some(false),
        "set" if l.left.contains_key(&id) => park(l),
        "set" if !l.plain() && set_apart(ix, l, &id, &r["now"]) => park(l),
        "item" => {
            let now = &r["now"];
            let sha_ok =
                now["sha256"].is_null() || now["sha256"].as_str().is_some_and(index::is_sha);
            let att_ok = now["attached_to"].is_null()
                || now["attached_to"].as_str().is_some_and(index::is_id);
            // (A recording or an export never travels: one said to be a recording, or one
            // here that stays here, passed over.)
            let stays =
                now["kind"] == crate::recording::KIND || ix.get(&id).is_some_and(Entry::local_only);
            if !sha_ok || !att_ok || stays {
                return Some(false);
            }
            let id = ix.resolve(&id).to_owned();
            let n = hash(now);
            let mine = ix.items.get(&id).map(|e| hash(&item_json(e)));
            let base = l.base.get(&id).cloned();
            let was = r["was"].as_str().map(str::to_owned);
            // (A choice made here is answered by this, whatever it says.)
            let chose = l.chose.remove(&id);
            if mine.as_deref() == Some(n.as_str()) {
                l.base.insert(id.clone(), n);
                l.choices.remove(&id);
                return Some(false);
            }
            // Two campuses chose at once, each otherwise (each kept its own, or each took
            // the other's): the choice of the campus with the lower id holds at both.
            if r["chose"] == true
                && let Some(c) = &chose
                && c["other"] == n.as_str()
                && was.as_deref().is_some_and(|w| c["kept"] == w)
            {
                if from < me {
                    put_item(ix, l, &id, r);
                    l.base.insert(id.clone(), n);
                    ix.tell("chosen", &id, Some(json!({"theirs": true, "by": by(l)})));
                    return Some(true);
                }
                return Some(false);
            }
            let clean = mine == base;
            if clean && (was == base || (mine.is_none() && !ix.trash.contains_key(&id))) {
                put_item(ix, l, &id, r);
                // (Made against this campus's version there: a choice waiting here is
                // settled by it.)
                if l.choices.remove(&id).is_some() {
                    ix.tell("chosen", &id, Some(json!({"theirs": true, "by": by(l)})));
                }
                l.base.insert(id, n);
                return Some(true);
            }
            if !force && clean {
                return None;
            }
            // Changed here too (or deleted here): both kept, a choice to make.
            if mine.is_none() {
                // (Deleted here: this campus's delete is sent on; theirs is a choice
                // only where the item still is.)
                return Some(false);
            }
            let mut c = r.clone();
            c["from"] = json!(from);
            l.choices.insert(id.clone(), c);
            ix.tell("needs_choice", &id, Some(json!({"from": from})));
            Some(true)
        }
        "item_gone" => {
            let id = ix.resolve(&id).to_owned();
            let mine = ix.items.get(&id).map(|e| hash(&item_json(e)));
            let base = l.base.remove(&id);
            l.choices.remove(&id);
            l.fetch.remove(&id);
            let Some(mine) = mine else {
                return Some(false);
            };
            let changed = Some(&mine) != base.as_ref();
            let used = !changed && used_here(ix, top, l, &id);
            let kept = changed || used;
            if l.local && (!everywhere || kept) {
                // Deletes stay local here (or it is used here): kept, this campus's own
                // from now on.
                let why = if changed {
                    kept::CHANGED_HERE
                } else if used {
                    kept::USED_HERE
                } else if r["ev"] == true {
                    kept::REFUSED
                } else {
                    kept::LOCAL
                };
                l.mark_gone(&id, from, Gone::of(r, why));
                l.own.insert(id.clone(), json!({"what": "item"}));
                said_gone(ix, l, &id);
                return Some(true);
            }
            // (Changed here meanwhile, or used here: kept, and sent again as new.)
            if kept {
                return Some(false);
            }
            let name = ix
                .items
                .get(&id)
                .map(|e| e.path.rsplit('/').next().unwrap_or(&e.path).to_owned());
            if trash(ix, &id, None).is_err() {
                return Some(false);
            }
            l.note_deleted(deleted_record(&id, "item", json!(name), r, from));
            if l.local {
                // (Put back from the trash here, it is back here only: this campus's
                // own, the others still without it.)
                l.mark_gone(&id, from, Gone::of(r, kept::PUT_BACK));
                l.own.insert(id.clone(), json!({"what": "item"}));
            }
            ix.tell("deleted_elsewhere", &id, Some(json!({"by": by(l)})));
            Some(true)
        }
        "item_left" => {
            l.base.remove(&id);
            Some(false)
        }
        "alias" => {
            let (Some(from_id), Some(to)) = (r["from"].as_str(), r["to"].as_str()) else {
                return Some(false);
            };
            if !index::is_id(from_id) || !index::is_id(to) {
                return Some(false);
            }
            // (Only an item this set's sync agreed is merged away: not any item of that id.)
            if ix.items.contains_key(from_id) && !l.base.contains_key(from_id) {
                return Some(false);
            }
            l.base.remove(from_id);
            l.choices.remove(from_id);
            l.fetch.remove(from_id);
            if ix.aliases.get(from_id).map(String::as_str) == Some(to) {
                return Some(false);
            }
            if ix.items.contains_key(from_id) {
                let _ = trash(ix, from_id, Some(to));
            } else {
                ix.put_alias(from_id, to);
                ix.tell("merged", from_id, Some(json!({"into": to})));
            }
            Some(true)
        }
        "set" => {
            let now = &r["now"];
            let here = ix.sets.get(&id).map(set_json);
            let mine = ix.sets.get(&id).map(|s| seen(s, &id, l));
            let base = l.sets.get(&id).cloned();
            // (A set here this sync never agreed nor holds under its top is left alone.)
            if mine.is_some() && base.is_none() && !under_top(ix, top, &id) {
                return Some(false);
            }
            remember(l, &id, now);
            if mine.as_ref() == Some(now) {
                l.sets.insert(id, now.clone());
                return Some(false);
            }
            let was = r["was"].as_str();
            // (Where both started from, when this campus changed the set since.)
            let mut started: Option<Value> = None;
            let taken = match &mine {
                // Changed here since (sent or not): merged from where both started, what
                // each side added and removed kept. The same at both campuses: the one
                // with the lower id's version first.
                // (One sent whole because this campus asked, nothing changed here since:
                // as it is there.)
                Some(m)
                    if (base.as_ref() != Some(m) || was != base.as_ref().map(hash).as_deref())
                        && !(r["again"] == true && base.as_ref() == Some(m)) =>
                {
                    let anc = was
                        .and_then(|w| l.hist.get(&id)?.iter().find(|h| hash(h) == w).cloned())
                        .unwrap_or_else(|| common(m, now));
                    let mut taken = if me < from {
                        merge_sets(&anc, now, m)
                    } else {
                        merge_sets(&anc, m, now)
                    };
                    // (The seconds this merge made hold the change of the campus with the
                    // higher id: said with each, the same at every campus.)
                    let made_by = if me < from { from } else { me };
                    if let Some(es) = taken["entries"].as_object_mut() {
                        for (e, v) in es.iter_mut() {
                            if v["conflict_of"].is_string()
                                && m["entries"].get(e).is_none()
                                && now["entries"].get(e).is_none()
                            {
                                v["conflict_by"] = json!(made_by);
                            }
                        }
                    }
                    started = Some(anc);
                    taken
                }
                _ => now.clone(),
            };
            // Entries another campus deleted, deletes staying local here: kept, this
            // campus's own from now on. (Not the second of an entry kept twice.)
            // (Not one deleted there for every campus, unless that is refused here.) The
            // same for folders: one deleted there stays here, with what it holds.
            let ev = if l.refuse { Vec::new() } else { strs(&r["ev"]) };
            // (What the other campus said of entry or folder `e`'s delete: when, by whom,
            // for every campus or not.)
            let sent_ev = strs(&r["ev"]);
            let one = |e: &str| {
                let mut x = r["del"]
                    .get(e)
                    .filter(|d| d.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                x["ev"] = json!(sent_ev.iter().any(|s| s == e));
                x
            };
            let mut dels: Vec<Value> = Vec::new();
            let mut went: Vec<String> = Vec::new();
            if let Some(m) = &mine {
                // (Of those: an entry whose item is held in use here stays, with the
                // folders it is in.)
                let marked = |x: &str| ix.holders(x).iter().any(|h| !h.contains('@'));
                let at = where_now(m);
                let mut stays: BTreeSet<String> = BTreeSet::new();
                for (e, v) in m["entries"].as_object().into_iter().flatten() {
                    if ev.contains(e)
                        && taken["entries"].get(e).is_none()
                        && v["item"].as_str().is_some_and(marked)
                    {
                        let mut up = e.clone();
                        for _ in 0..=index::MAX_SET_DEPTH + 1 {
                            if !stays.insert(up.clone()) {
                                break;
                            }
                            match at.get(&up).and_then(|w| w[0].as_str()) {
                                Some(f) if !f.is_empty() => up = f.to_owned(),
                                _ => break,
                            }
                        }
                    }
                }
                for (k, what) in [("entries", "entry"), ("folders", "folder")] {
                    for (e, v) in m[k].as_object().into_iter().flatten() {
                        if taken[k].get(e).is_some() {
                            continue;
                        }
                        if ev.contains(e) && !stays.contains(e) {
                            went.push(e.clone());
                            dels.push(deleted_record(e, what, v["name"].clone(), &one(e), from));
                        } else if (l.local || stays.contains(e)) && v["conflict_of"].is_null() {
                            let why = if stays.contains(e) {
                                kept::USED_HERE
                            } else if sent_ev.contains(e) {
                                kept::REFUSED
                            } else {
                                kept::LOCAL
                            };
                            l.mark_gone(e, from, Gone::of(&one(e), why));
                            l.own.insert(e.clone(), json!({"what": what, "set": id}));
                        } else if v["conflict_of"].is_null() {
                            // (Deletes travel here: gone here too.)
                            dels.push(deleted_record(e, what, v["name"].clone(), &one(e), from));
                        }
                    }
                }
            }
            // (Not taken in, the library full of sets: not agreed either, so this campus
            // never sends it on as deleted.)
            if mine.as_ref() != Some(&taken) {
                let put = held(taken.clone(), here.as_ref(), l, &id);
                if here.as_ref() != Some(&put) && !put_set(ix, &id, &put, top) {
                    return Some(false);
                }
            }
            for d in dels {
                l.note_deleted(d);
            }
            // A list's order given here since both agreed, and the other campus's newer
            // one held: said, so whoever gave the one here can be told.
            if let (Some(m), Some(anc)) = (&mine, &started)
                && !m["layout"].is_null()
            {
                let (was, own, got) = (lists(anc), lists(m), lists(&taken));
                let at = |v: &Value, l: &str| {
                    v["ordered"][l]
                        .as_u64()
                        .unwrap_or_else(|| v["layout_at"].as_u64().unwrap_or(0))
                };
                let campus = by(l);
                let rev = ix.sets.get(&id).map_or(0, |s| s.rev);
                for (list, order) in &own {
                    // (As far as both still hold the same things in it.)
                    let Some(now) = got.get(list) else { continue };
                    let both = |a: &Vec<String>, b: &Vec<String>| -> Vec<String> {
                        a.iter().filter(|x| b.contains(x)).cloned().collect()
                    };
                    if was.get(list) != Some(order)
                        && at(m, list) > at(anc, list)
                        && at(&taken, list) != at(m, list)
                        && both(order, now) != both(now, order)
                    {
                        ix.note_with(
                            "set_changed",
                            &id,
                            Some(json!({"what": "layout", "rev": rev,
                                "replaced": {"at": at(m, list), "by": campus,
                                    "folder": list}})),
                        );
                    }
                }
            }
            if !went.is_empty() {
                ix.tell(
                    "deleted_elsewhere",
                    &id,
                    Some(json!({"ids": went, "by": by(l)})),
                );
            }
            // (Agreed as theirs: what the merge added is sent on against it.)
            l.sets.insert(id, now.clone());
            Some(true)
        }
        "set_gone" => {
            // (Only a set this sync agreed: not any set of that id.)
            if l.sets.remove(&id).is_none() {
                return Some(false);
            }
            if l.local && ix.sets.contains_key(&id) && !everywhere {
                // Deletes stay local here: kept, this campus's own from now on.
                let why = if r["ev"] == true {
                    kept::REFUSED
                } else {
                    kept::LOCAL
                };
                l.mark_gone(&id, from, Gone::of(r, why));
                l.own.insert(id.clone(), json!({"what": "set"}));
                return Some(true);
            }
            let name = ix.sets.get(&id).map(|s| s.name.clone());
            let dropped = drop_set(ix, &id);
            if dropped {
                l.note_deleted(deleted_record(&id, "set", json!(name), r, from));
                ix.tell("deleted_elsewhere", &id, Some(json!({"by": by(l)})));
            }
            Some(dropped)
        }
        _ => Some(false),
    }
}

/// What sync deleted here ([`Link::deleted`]): `id` (a `what`, named `name`) by the delete
/// campus `from` sent in record `r` (its `at` and `by`, else now and not known).
pub(super) fn deleted_record(id: &str, what: &str, name: Value, r: &Value, from: &str) -> Value {
    let g = Gone::of(r, "");
    json!({"id": id, "what": what, "name": name, "at": g.at, "by": g.by, "campus": from,
        "everywhere": g.everywhere})
}

/// Says on the feed which campuses no longer have item `id` (none: all have it again).
pub(super) fn said_gone(ix: &mut Index, l: &Link, id: &str) {
    if ix.items.contains_key(id) {
        let g = l.gone_at(id).unwrap_or_else(|| json!([]));
        ix.note_with("changed", id, Some(json!({"gone_at": g})));
    }
}

/// Whether item `id` (as another campus says it, `now`) is in a set this campus takes
/// of synced set `top`, or attached to one that is.
pub(super) fn taken_here(ix: &Index, top: &str, l: &Link, id: &str, now: &Value) -> bool {
    // (No set kept from here: every item of the synced set is.)
    let sets = |m: &BTreeMap<String, Value>| m.values().any(|k| k["what"] == "set");
    if l.out.is_empty() && !sets(&l.left) && !sets(&l.own) {
        return true;
    }
    let of = |id: &str| {
        synced_sets(ix, top, l).iter().any(|s| {
            let s = &ix.sets[s];
            s.items.iter().any(|i| ix.resolve(i) == id)
                || s.entries
                    .values()
                    .any(|e| e.item.as_deref().is_some_and(|i| ix.resolve(i) == id))
        })
    };
    let id = ix.resolve(id);
    of(id)
        || now["attached_to"]
            .as_str()
            .is_some_and(|a| of(ix.resolve(a)))
}

/// Whether set `id` (as another campus says it, `now`) is one not taken here now: kept
/// apart here, or under a set this campus left, keeps apart or waits for.
pub(super) fn set_apart(ix: &Index, l: &Link, id: &str, now: &Value) -> bool {
    if ix.sets.contains_key(id) {
        return kept_apart(ix, l, id);
    }
    now["parent"].as_str().is_some_and(|p| {
        l.left.contains_key(p)
            || l.parked.contains_key(p)
            || (ix.sets.contains_key(p) && kept_apart(ix, l, p))
    })
}

/// Takes in what waited (`parked`) and no longer needs to: sets first, each once what
/// it is under is here, then items. Whether the index changed.
pub(super) fn unpark(ix: &mut Index, top: &str, me: &str, l: &mut Link) -> bool {
    l.turn += 1;
    let mut changed = false;
    loop {
        let ready: Vec<String> = l
            .parked
            .iter()
            .filter(|(id, p)| {
                let r = &p["r"];
                !l.left.contains_key(*id)
                    && match r["k"].as_str() {
                        Some("set") => !set_apart_but(ix, l, id, &r["now"]),
                        _ => taken_here(ix, top, l, id, &r["now"]),
                    }
            })
            .map(|(id, _)| id.clone())
            .collect();
        if ready.is_empty() {
            return changed;
        }
        // (Sets before items: an item is taken once its set is here.)
        let sets: Vec<&String> = ready
            .iter()
            .filter(|id| l.parked[*id]["r"]["k"] == "set")
            .collect();
        let now: Vec<String> = if sets.is_empty() {
            ready.clone()
        } else {
            sets.into_iter().cloned().collect()
        };
        for id in now {
            let Some(p) = l.parked.remove(&id) else {
                continue;
            };
            let from = p["from"].as_str().unwrap_or("").to_owned();
            changed |= take_one(ix, top, me, l, &from, &p["r"], true).unwrap_or(false);
        }
    }
}

/// As [`set_apart`], a set waiting itself not counted as waited for.
pub(super) fn set_apart_but(ix: &Index, l: &Link, id: &str, now: &Value) -> bool {
    if ix.sets.contains_key(id) {
        return kept_apart(ix, l, id);
    }
    now["parent"].as_str().is_some_and(|p| {
        l.left.contains_key(p)
            || (p != id && l.parked.contains_key(p))
            || (ix.sets.contains_key(p) && kept_apart(ix, l, p))
    })
}

/// Takes again what this campus left (`ids`: items, sets under the top, entries), as the
/// other campuses have it now. How many were.
pub(super) fn rejoin(ix: &mut Index, top: &str, me: &str, l: &mut Link, ids: &[String]) -> usize {
    l.turn += 1;
    let mut n = 0;
    let mut todo: VecDeque<String> = ids.iter().cloned().collect();
    while let Some(id) = todo.pop_front() {
        let Some(kept) = l.left.remove(&id) else {
            continue;
        };
        n += 1;
        // (A media item taken out of a set here only was never said to be gone.)
        if kept["what"] != "set_item" {
            l.notes.push(json!({"k": "back", "id": id}));
        }
        match kept["what"].as_str().unwrap_or("") {
            "set_item" => {
                let (Some(s), Some(item)) = (kept["set"].as_str(), kept["item"].as_str()) else {
                    continue;
                };
                let (Some(set), Some(agreed)) = (ix.sets.get(s), l.sets.get(s)) else {
                    continue;
                };
                // (In the set again, where the others have it now.)
                let mut v = set_json(set);
                put_media(&mut v, agreed, item);
                put_set(ix, s, &v, top);
            }
            "item" => {
                if !ix.items.contains_key(&id) && ix.trash.contains_key(&id) {
                    let _ = ix.restore(&id);
                }
                if let Some(p) = l.parked.remove(&id) {
                    let r = &p["r"];
                    put_item(ix, l, &id, r);
                    l.base.insert(id.clone(), hash(&r["now"]));
                }
            }
            "folder" => {
                let Some(s) = kept["set"].as_str().map(str::to_owned) else {
                    continue;
                };
                let (Some(set), Some(agreed)) = (ix.sets.get(&s), l.sets.get(&s)) else {
                    continue;
                };
                // (As the others have it now, with what is still where the delete put
                // it, and the media items that left the set with it.)
                let mut v = set_json(set);
                let at = where_now(&v);
                let still = |m: &str| {
                    let w = &kept["members"][m];
                    !w.is_null() && at.get(m) == Some(w)
                };
                // (What the others put into it since is a level up here: in it again.)
                let theirs = strs(&agreed["layout"][&id]);
                let pull = |m: &str| {
                    still(m) || (kept["members"][m].is_null() && theirs.iter().any(|x| x == m))
                };
                restore(&mut v, agreed, &id, &pull, &strs(&kept["out"]));
                put_set(ix, &s, &v, top);
            }
            "entry" => {
                let Some(s) = kept["set"].as_str().map(str::to_owned) else {
                    continue;
                };
                let (Some(set), Some(agreed)) = (ix.sets.get(&s), l.sets.get(&s)) else {
                    continue;
                };
                let v = shared(
                    set_json(set),
                    Some(agreed),
                    &|x| x == id,
                    &|_| false,
                    &|_| false,
                    &Folders {
                        still: &|_, _| true,
                        back: &|_| Vec::new(),
                        took: &|_| false,
                    },
                );
                put_set(ix, &s, &v, top);
            }
            _ => {
                // The set as it waits, then under its parent again; the sets deleted
                // with it come too.
                let Some(p) = l.parked.remove(&id) else {
                    continue;
                };
                let from = p["from"].as_str().unwrap_or("").to_owned();
                take_one(ix, top, me, l, &from, &p["r"], true);
                if let Some(pid) = p["r"]["now"]["parent"].as_str()
                    && let (Some(set), Some(agreed)) = (ix.sets.get(pid), l.sets.get(pid))
                {
                    let v = shared(
                        set_json(set),
                        Some(agreed),
                        &|x| x == id,
                        &|_| false,
                        &|_| false,
                        &Folders {
                            still: &|_, _| true,
                            back: &|_| Vec::new(),
                            took: &|_| false,
                        },
                    );
                    let v = held(v, None, l, pid);
                    put_set(ix, pid, &v, top);
                }
                todo.extend(
                    l.left
                        .iter()
                        .filter(|(c, k)| {
                            k["what"] == "set" && l.parked[*c]["r"]["now"]["parent"] == id.as_str()
                        })
                        .map(|(c, _)| c.clone()),
                );
            }
        }
    }
    if n > 0 {
        unpark(ix, top, me, l);
    }
    n
}
