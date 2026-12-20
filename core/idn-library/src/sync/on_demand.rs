//! Pins, fetches and letting go of files when the library syncs on demand.

use super::*;

impl SetSync {
    /// `holder`'s pins: `how` `set` (all of them, as given), `add` or `remove`, items `ids`,
    /// sets `sets` (a pinned set's items and the sets under it) and, per set, kinds of
    /// entry `kinds` (the content of every entry of those kinds in the set and the sets
    /// under it, not the sets' media items; `remove` with no kinds for a set: all of that
    /// set's). The holder's count of pins then.
    pub fn pins(
        &self,
        ix: &Index,
        holder: &str,
        how: &str,
        ids: &[String],
        sets: &[String],
        kinds: &BTreeMap<String, Vec<String>>,
    ) -> Result<usize, String> {
        if holder.is_empty() || holder.len() > 128 {
            return Err("holder: a name of up to 128 characters".into());
        }
        let kind_ok = |k: &str| {
            !k.is_empty()
                && k.len() <= index::MAX_SET_ENTRY_KIND
                && k.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        if let Some(k) = kinds.values().flatten().find(|k| !kind_ok(k.as_str())) {
            return Err(format!(
                "kinds: {k:?}: an entry's kind, 1 to {} of a-z, 0-9 and -",
                index::MAX_SET_ENTRY_KIND
            ));
        }
        let mut st = self.state.lock_ok();
        if !st.pins.contains_key(holder) && st.pins.len() >= MAX_PIN_HOLDERS && how != "remove" {
            return Err(format!("at most {MAX_PIN_HOLDERS} holders pin"));
        }
        let mut p = st.pins.get(holder).cloned().unwrap_or_default();
        let ids = ids.iter().map(|i| ix.resolve(i).to_owned());
        match how {
            "set" => {
                p.ids = ids.collect();
                p.sets = sets.iter().cloned().collect();
                p.kinds = kinds
                    .iter()
                    .map(|(s, k)| (s.clone(), k.iter().cloned().collect()))
                    .collect();
            }
            "add" => {
                p.ids.extend(ids);
                p.sets.extend(sets.iter().cloned());
                for (s, k) in kinds {
                    p.kinds
                        .entry(s.clone())
                        .or_default()
                        .extend(k.iter().cloned());
                }
            }
            "remove" => {
                for i in ids {
                    p.ids.remove(&i);
                }
                for s in sets {
                    p.sets.remove(s);
                }
                for (s, k) in kinds {
                    if k.is_empty() {
                        p.kinds.remove(s);
                    } else if let Some(have) = p.kinds.get_mut(s) {
                        for x in k {
                            have.remove(x);
                        }
                    }
                }
            }
            _ => return Err("how: set, add or remove".into()),
        }
        p.kinds.retain(|_, k| !k.is_empty());
        let n = p.count();
        if n > MAX_PINS {
            return Err(format!("at most {MAX_PINS} pins a holder"));
        }
        if n == 0 {
            st.pins.remove(holder);
        } else {
            st.pins.insert(holder.to_owned(), p);
        }
        settle_fetches(ix, &mut st);
        self.save(&st);
        Ok(n)
    }

    /// `holder`'s pins: `{"count", "ids", "sets", "kinds": {SET: [kinds]}}` (none: all
    /// empty).
    pub fn pinned(&self, holder: &str) -> Value {
        let st = self.state.lock_ok();
        let p = st.pins.get(holder).cloned().unwrap_or_default();
        json!({"count": p.count(), "ids": p.ids, "sets": p.sets, "kinds": p.kinds})
    }

    /// Items `ids` fetched now (those here only as entries). How many are on their way.
    pub fn fetch(&self, ix: &Index, ids: &[String]) -> usize {
        let mut st = self.state.lock_ok();
        for id in ids {
            let id = ix.resolve(id);
            if ix.items.get(id).is_some_and(|e| e.away) && st.wanted.len() < MAX_PINS {
                st.wanted.insert(id.to_owned());
            }
        }
        settle_fetches(ix, &mut st);
        self.save(&st);
        ids.iter()
            .filter(|i| {
                st.links
                    .values()
                    .any(|l| l.fetch.contains_key(ix.resolve(i)))
            })
            .count()
    }

    /// Files of synced items let go of here when asked (on-demand only): items `ids` and
    /// the items of set `set` (a synced set or a set under one); neither given, every
    /// synced item. Each stays listed, `away`, fetched again when pinned or asked for.
    /// Never one pinned, asked for or held in use, one the place isn't known to have, one
    /// whose bytes are on their way in, nor one on a share the library may not write to;
    /// one used lately goes too. `{"files", "bytes", "kept"}` (`kept`: of those asked
    /// for, how many still have their file here).
    pub fn let_go_here(
        &self,
        ix: &mut Index,
        ids: &[String],
        set: Option<&str>,
    ) -> Result<Value, String> {
        let st = self.state.lock_ok();
        if !st.on_demand {
            return Err("the library keeps a full copy".into());
        }
        let mut scope: BTreeSet<String> = ids
            .iter()
            .map(|i| ix.resolve(i).to_owned())
            .filter(|i| ix.items.contains_key(i))
            .collect();
        if let Some(set) = set {
            if !st.links.keys().any(|t| under_top(ix, t, set)) {
                return Err("set: a synced set or a set under one".into());
            }
            scope.extend(link_items(ix, &descendants(ix, set)));
        } else if ids.is_empty() {
            for top in st.links.keys() {
                scope.extend(link_items(ix, &descendants(ix, top)));
            }
        }
        let cands = let_go_candidates(ix, &st, Some(&scope), true).unwrap_or_default();
        let (files, bytes) = let_go_of(ix, cands, &|| false);
        let kept = scope
            .iter()
            .filter(|i| ix.items.get(*i).is_some_and(|e| !e.away))
            .count();
        Ok(json!({"files": files, "bytes": bytes, "kept": kept}))
    }

    /// The synced items here: `{"on_demand", "synced", "local", "not_local", "pinned"}`
    /// ("3 of 40 not on this box").
    pub fn space(&self, ix: &Index) -> Value {
        let st = self.state.lock_ok();
        let mut synced = BTreeSet::new();
        for top in st.links.keys() {
            synced.extend(link_items(ix, &descendants(ix, top)));
        }
        let away = synced
            .iter()
            .filter(|i| ix.items.get(*i).is_some_and(|e| e.away))
            .count();
        let pinned = kept_ids(ix, &st).map_or(synced.len(), |k| k.intersection(&synced).count());
        json!({"on_demand": st.on_demand, "synced": synced.len(), "local": synced.len() - away,
            "not_local": away, "pinned": pinned})
    }
}

/// The items kept here on-demand ([`asked_ids`]). `None`: not on-demand, every item kept.
pub(super) fn kept_ids(ix: &Index, st: &State) -> Option<BTreeSet<String>> {
    st.on_demand.then(|| asked_ids(ix, st))
}

/// The items pinned (items, the items of pinned sets and the sets under them, and the
/// content of their entries of the kinds pinned in a set) and asked for, with their
/// attachments: fetched whatever their size.
pub(super) fn asked_ids(ix: &Index, st: &State) -> BTreeSet<String> {
    let mut k: BTreeSet<String> = st.wanted.clone();
    for p in st.pins.values() {
        k.extend(p.ids.iter().map(|i| ix.resolve(i).to_owned()));
        for s in &p.sets {
            k.extend(link_items(ix, &descendants(ix, s)));
        }
        for (s, kinds) in &p.kinds {
            k.extend(entry_items(ix, &descendants(ix, s), kinds));
        }
    }
    let att: Vec<String> = k
        .iter()
        .flat_map(|i| ix.attachments_of(i).into_iter().map(|(a, _)| a))
        .collect();
    k.extend(att);
    k
}

/// The items that are the content of the entries of kinds `kinds` in sets `sets` (through
/// their aliases), never the sets' media items.
pub(super) fn entry_items(
    ix: &Index,
    sets: &[String],
    kinds: &BTreeSet<String>,
) -> BTreeSet<String> {
    sets.iter()
        .filter_map(|s| ix.sets.get(s))
        .flat_map(|set| set.entries.values())
        .filter(|e| kinds.contains(&e.kind))
        .filter_map(|e| e.item.as_deref())
        .map(|i| ix.resolve(i).to_owned())
        .collect()
}

/// On-demand, files of synced items let go of until `enough` (each still listed, `away`,
/// fetched again when pinned or asked for): never one pinned, asked for or held in use
/// (here or at another campus), nor one used within the trash's days, nor one the place
/// isn't known to have (sent from here or fetched from it: one no campus sent can't come
/// back), nor one on an indexed share the library may not write to; the least recently
/// used first. How many.
pub(super) fn let_go(ix: &mut Index, st: &State, enough: &dyn Fn() -> bool) -> usize {
    let Some(cands) = let_go_candidates(ix, st, None, false) else {
        return 0;
    };
    let_go_of(ix, cands, enough).0
}

/// The synced items whose files [`let_go`] may let go of, the least recently used first;
/// only those in `scope` when given. `asked` (a let-go asked for, not room made): one
/// used within the trash's days goes too, one whose bytes are on their way in doesn't.
/// `None`: not on-demand.
pub(super) fn let_go_candidates(
    ix: &Index,
    st: &State,
    scope: Option<&BTreeSet<String>>,
    asked: bool,
) -> Option<Vec<String>> {
    let kept = kept_ids(ix, st)?;
    let old = idn_common::epoch::secs().saturating_sub(ix.trash_days() * 86_400);
    let mut synced = BTreeSet::new();
    for top in st.links.keys() {
        synced.extend(link_items(ix, &descendants(ix, top)));
    }
    let mut cands: Vec<(u64, String)> = synced
        .into_iter()
        .filter(|id| scope.is_none_or(|s| s.contains(id)))
        .filter(|id| !asked || !st.links.values().any(|l| l.fetch.contains_key(id)))
        .filter_map(|id| {
            let e = ix.items.get(&id)?;
            let last = e.used.max(e.added);
            let in_place = e
                .sha256
                .as_ref()
                .is_some_and(|sha| st.links.values().any(|l| l.files.contains(sha)));
            (!e.away
                && in_place
                && ix.may_write(&e.path)
                && !kept.contains(&id)
                && ix.holders(&id).is_empty()
                && (asked || last < old))
                .then_some((last, id))
        })
        .collect();
    cands.sort();
    Some(cands.into_iter().map(|(_, id)| id).collect())
}

/// The files of items `ids` let go of in that order until `enough` (each still listed,
/// `away`): how many, and their bytes.
pub(super) fn let_go_of(
    ix: &mut Index,
    ids: Vec<String>,
    enough: &dyn Fn() -> bool,
) -> (usize, u64) {
    let (mut n, mut bytes) = (0, 0);
    for id in ids {
        if enough() {
            break;
        }
        let Some((f, size)) = ix
            .items
            .get(&id)
            .and_then(|e| Some((ix.full(&e.path)?, e.size)))
        else {
            continue;
        };
        if std::fs::remove_file(&f).is_err() {
            continue;
        }
        if let Some(e) = ix.items.get_mut(&id) {
            e.away = true;
        }
        ix.note_with("changed", &id, Some(json!({"state": "not_local"})));
        n += 1;
        bytes += size;
    }
    (n, bytes)
}

/// The files to fetch made to fit what is kept: an item here only as an entry is fetched
/// when kept and within the size limit (or pinned or asked for), not otherwise (one whose
/// file is here keeps getting its new bytes). Whether anything changed.
pub(super) fn settle_fetches(ix: &Index, st: &mut State) -> bool {
    // (Asked for, then deleted or merged away: no longer asked for.)
    let before = st.wanted.len();
    st.wanted
        .retain(|id| ix.items.get(id).is_some_and(|e| e.away));
    let mut changed = st.wanted.len() != before;
    let asked = asked_ids(ix, st);
    let kept = st.on_demand.then_some(&asked);
    let keeps = |id: &str| {
        kept.is_none_or(|k| k.contains(id))
            && (asked.contains(id) || ix.items.get(id).is_none_or(|e| !ix.too_big_to_sync(e.size)))
    };
    for (top, l) in st.links.iter_mut() {
        let before = l.fetch.len();
        l.fetch
            .retain(|id, _| keeps(id) || ix.items.get(id).is_some_and(|e| !e.away));
        changed |= l.fetch.len() != before;
        // (No longer waited for: no longer asked for.)
        let shas: BTreeSet<&String> = l.fetch.values().map(|f| &f.sha256).collect();
        let before = l.missing.len();
        l.missing.retain(|s| shas.contains(s));
        changed |= l.missing.len() != before;
        for id in link_items(ix, &descendants(ix, top)) {
            let Some(e) = ix.items.get(&id) else { continue };
            let Some(sha) = &e.sha256 else { continue };
            if e.away && keeps(&id) && !l.fetch.contains_key(&id) && !l.choices.contains_key(&id) {
                l.fetch.insert(
                    id,
                    Fetch {
                        sha256: sha.clone(),
                        why: String::new(),
                    },
                );
                changed = true;
            }
        }
    }
    changed
}
