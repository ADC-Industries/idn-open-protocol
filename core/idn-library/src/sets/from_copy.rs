//! Sets taken from a copy of the library (a backup's index, in its readable form): added,
//! or put in place of the sets here with the same ids.

use super::*;

impl Index {
    /// The sets of a copy of the library taken in (`copy`: its index in readable form,
    /// [`index::readable_index`]). Each set the copy has and this library doesn't is added
    /// (while there is room, [`MAX_SETS`]); with `replace` each set it has too is put in
    /// place of the one here (that one kept as a version by `by`, as an overwrite keeps
    /// one; one the same as the copy's left as it is). Sets only here are left as they
    /// are, under their parents.
    ///
    /// Each set taken goes under its parent in the copy when that set is here once all are
    /// taken, else to the top (with the rights of the set at the top of its tree in the
    /// copy); never under itself. Its child sets are those of the copy that are here,
    /// in the copy's order, then those it had here that are still under it. A set gaining
    /// a child is told `order`; one added `made`; one replaced `restored` (and `moved`
    /// when its parent changed).
    ///
    /// Members are kept as the copy has them, items not here too: a set keeps any id, and
    /// lists only the items here, so an item whose file comes back later
    /// ([`Index::expect_back`]) is in its sets again. (A change to a set's items drops the
    /// ids that are neither an item here, nor in the trash, nor expected back.)
    ///
    /// How many sets were added or replaced.
    pub(crate) fn take_sets(&mut self, copy: &Value, replace: bool, by: &str) -> usize {
        let theirs: BTreeMap<String, Set> = copy["sets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Set::from_json)
            .map(|s| (s.id.clone(), s))
            .collect();
        if theirs.is_empty() {
            return 0;
        }
        let their_top: Vec<String> = copy["top_sets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|i| index::is_id(i))
            .map(str::to_owned)
            .collect();
        // The copy's sets, parents before children: its tree walked from its top, then any
        // that walk doesn't reach.
        let mut order: Vec<String> = Vec::with_capacity(theirs.len());
        let mut seen: HashSet<String> = HashSet::new();
        let mut todo: Vec<String> = their_top
            .iter()
            .chain(
                theirs
                    .values()
                    .filter(|s| s.parent.as_ref().is_none_or(|p| !theirs.contains_key(p)))
                    .map(|s| &s.id),
            )
            .cloned()
            .collect();
        todo.reverse();
        while let Some(id) = todo.pop() {
            let Some(s) = theirs.get(&id) else {
                continue;
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            order.push(id);
            todo.extend(s.children.iter().rev().cloned());
        }
        for id in theirs.keys() {
            if seen.insert(id.clone()) {
                order.push(id.clone());
            }
        }
        // Those taken.
        let mut room = MAX_SETS.saturating_sub(self.sets.len());
        let take: Vec<String> = order
            .into_iter()
            .filter(|id| {
                if self.sets.contains_key(id) {
                    return replace;
                }
                if room == 0 {
                    return false;
                }
                room -= 1;
                true
            })
            .collect();
        let taking: HashSet<String> = take.iter().cloned().collect();
        // Each one's parent: its parent in the copy when that is here once all are taken,
        // else the top; the top too when that would put it inside itself (walked up by the
        // parents the sets will have).
        let mut parent: HashMap<String, Option<String>> = HashMap::new();
        for id in &take {
            let want = theirs[id]
                .parent
                .clone()
                .filter(|p| taking.contains(p) || self.sets.contains_key(p));
            let up = |x: &str| -> Option<String> {
                match parent.get(x) {
                    Some(p) => p.clone(),
                    None if taking.contains(x) => theirs[x].parent.clone(),
                    None => self.sets.get(x).and_then(|s| s.parent.clone()),
                }
            };
            let (mut at, mut steps, mut inside) = (want.clone(), 0, false);
            while let Some(p) = at {
                steps += 1;
                if p == *id || steps > self.sets.len() + theirs.len() {
                    inside = true;
                    break;
                }
                at = up(&p);
            }
            parent.insert(id.clone(), if inside { None } else { want });
        }
        // Each one put in.
        let mut taken: Vec<String> = Vec::new();
        let mut before: HashMap<String, Set> = HashMap::new();
        for id in &take {
            let mut s = theirs[id].clone();
            let p = parent[id].clone();
            // (One at the top that was under another in the copy: who may see and change
            // it as there.)
            if p.is_none() && s.parent.is_some() {
                s.rights = top_rights(&theirs, id);
            }
            s.parent = p;
            match self.sets.get(id).cloned() {
                Some(mine) => {
                    s.children.clone_from(&mine.children);
                    if (Set {
                        rev: mine.rev,
                        ..s.clone()
                    }) == mine
                    {
                        continue;
                    }
                    self.keep_replaced("set", id, mine.to_json(), by);
                    s.rev = mine.rev.max(s.rev) + 1;
                    before.insert(id.clone(), mine);
                }
                None => {
                    s.rev = s.rev.max(1);
                    s.children.clear();
                }
            }
            self.sets.insert(id.clone(), s);
            // (Settled as it was read.)
            self.sets.mark_settled(id);
            taken.push(id.clone());
        }
        if taken.is_empty() {
            return 0;
        }
        for id in &taken {
            let (rev, p) = {
                let s = &self.sets[id];
                (s.rev, s.parent.clone())
            };
            match before.get(id) {
                None => self.set_tell(id, rev, "made", json!({ "parent": p })),
                Some(mine) => {
                    self.set_tell(id, rev, "restored", json!({}));
                    if mine.parent != p {
                        self.set_tell(id, rev, "moved", json!({ "parent": p }));
                    }
                }
            }
        }
        // The lists of child sets (and the top's) that hold a set taken, held one before,
        // or are a taken set's own.
        let mut owners: BTreeSet<Option<String>> = BTreeSet::new();
        for id in &taken {
            owners.insert(self.sets[id].parent.clone());
            owners.insert(Some(id.clone()));
            if let Some(mine) = before.get(id) {
                owners.insert(mine.parent.clone());
            }
        }
        let taken_now: HashSet<&String> = taken.iter().collect();
        for owner in owners {
            let (now, base): (Vec<String>, Vec<String>) = match &owner {
                None => (self.top_sets.clone(), self.top_sets.clone()),
                Some(o) => {
                    let Some(s) = self.sets.get(o) else {
                        continue;
                    };
                    let base = match before.get(o) {
                        // (Replaced: the copy's order, then those it had here.)
                        Some(mine) => theirs[o]
                            .children
                            .iter()
                            .chain(&mine.children)
                            .cloned()
                            .collect(),
                        None if taken_now.contains(o) => theirs[o].children.clone(),
                        None => s.children.clone(),
                    };
                    (s.children.clone(), base)
                }
            };
            // (Where a set is: under its parent when that is a set here, else at the top.)
            let under = |c: &str| {
                self.sets.get(c).map(|s| {
                    s.parent
                        .as_deref()
                        .filter(|p| self.sets.contains_key(*p))
                        .map(str::to_owned)
                })
            };
            let mut once = HashSet::new();
            let mut list: Vec<String> = base
                .into_iter()
                .filter(|c| under(c.as_str()).as_ref() == Some(&owner) && once.insert(c.clone()))
                .collect();
            for id in &taken {
                if under(id.as_str()).as_ref() == Some(&owner) && once.insert(id.clone()) {
                    list.push(id.clone());
                }
            }
            if list == now {
                continue;
            }
            match owner {
                None => self.top_sets = list,
                Some(o) => {
                    if let Some((s, _)) = self.sets.edit(&o) {
                        s.children = list;
                    }
                    if !taken_now.contains(&o) {
                        self.set_children_changed(&o);
                    }
                }
            }
        }
        taken.len()
    }
}

/// The rights of the set at the top of set `id`'s tree in `sets` (a copy's sets).
fn top_rights(sets: &BTreeMap<String, Set>, id: &str) -> Option<Rights> {
    let mut at = sets.get(id)?;
    for _ in 0..sets.len() {
        match at.parent.as_ref().and_then(|p| sets.get(p)) {
            Some(p) => at = p,
            None => break,
        }
    }
    at.rights.clone()
}
