//! The rounds of the sync: the index changes and the files, sent and taken.

use super::*;

impl SetSync {
    /// The synced sets in the place: `[{"set", "name", "campuses": [{"id", "name",
    /// "here"?: true}]}]` (to choose one to take). A campus's `name` is `null` until it
    /// has said it; this campus is the one `here`.
    pub fn in_place(&self) -> io::Result<Vec<Value>> {
        self.asked.store(
            idn_common::epoch::secs(),
            std::sync::atomic::Ordering::Relaxed,
        );
        let Some(p) = self.place() else {
            return Ok(Vec::new());
        };
        // (What the campuses of a set synced here say of themselves is known already:
        // read from the place only for the others.)
        let (me, my_name, known) = {
            let st = self.state.lock_ok();
            let known: BTreeMap<String, BTreeMap<String, Value>> = st
                .links
                .iter()
                .map(|(t, l)| {
                    let far = l
                        .far
                        .iter()
                        .map(|(c, a)| (c.clone(), json!({"name": a["name"], "set": a["set"]})));
                    (t.clone(), far.collect::<BTreeMap<_, _>>())
                })
                .collect();
            (st.campus.clone(), st.name.clone(), known)
        };
        let mut out = Vec::new();
        for set in p.list("")? {
            let campuses = p.list(&format!("{set}/c"))?;
            let far = known.get(&set);
            let mut name = Value::Null;
            let mut list = Vec::new();
            for c in &campuses {
                let here = *c == me;
                let had = if here {
                    None
                } else {
                    far.and_then(|f| f.get(c))
                };
                // (This campus's own: read only for the set's name, when no other gave it.)
                let read = if had.is_none() && (!here || name.is_null()) {
                    p.get(&format!("{set}/c/{c}/about"))?
                        .and_then(|b| decode(&b))
                } else {
                    None
                };
                let about = had.or(read.as_ref());
                if name.is_null()
                    && let Some(a) = about
                {
                    name = a["set"].clone();
                }
                let mut e =
                    json!({"id": c, "name": about.map_or(Value::Null, |a| a["name"].clone())});
                if here {
                    e["name"] = json!(my_name);
                    e["here"] = json!(true);
                }
                list.push(e);
            }
            if !list.is_empty() {
                out.push(json!({"set": set, "name": name, "campuses": list}));
            }
        }
        Ok(out)
    }

    /// A copy of this library (its folder restored or copied at another campus, its sync
    /// state with it) sending under the same campus id: a batch in this campus's folder
    /// numbered past what this library wrote there. This library then takes a new campus
    /// id and reads the other copy's batches as another campus's, from where the two parted
    /// (so neither skips the other's changes, nor writes over its batches).
    pub(super) fn part_from_a_copy(&self, place: &dyn Place) -> io::Result<()> {
        let (campus, tops): (String, Vec<(String, u64)>) = {
            let st = self.state.lock_ok();
            let tops = st
                .links
                .iter()
                .filter(|(_, l)| l.mode.sends())
                .map(|(t, l)| (t.clone(), l.next))
                .collect();
            (st.campus.clone(), tops)
        };
        for (top, next) in tops {
            let theirs = place
                .list(&format!("{top}/c/{campus}"))?
                .iter()
                .filter_map(|x| x.parse::<u64>().ok())
                .any(|n| n >= next);
            if !theirs {
                continue;
            }
            let mut st = self.state.lock_ok();
            let fresh = index::new_id();
            idn_open_protocol::log::log(&format!(
                "library: sync: another copy of this library sends as campus {campus} \
                 (restored or copied from it): this one goes on as campus {fresh}"
            ));
            for l in st.links.values_mut() {
                match l.next.checked_sub(1) {
                    Some(last) => l.read.insert(campus.clone(), last),
                    None => l.read.remove(&campus),
                };
                l.next = 0;
                l.told.clear();
            }
            st.campus = fresh;
            self.save(&st);
            return Ok(());
        }
        Ok(())
    }

    /// One round of the index's changes: what changed here sent, what the other campuses
    /// sent taken in (`done` called with the index held when something was). Whether
    /// anything was taken in.
    pub fn step(&self, index: &Mutex<Index>, done: &dyn Fn(&Index)) -> io::Result<bool> {
        let Some(place) = self.place() else {
            return Ok(false);
        };
        let _one = self.stepping.lock_ok();
        if self.state.lock_ok().index_in_hours && !place.in_hours() {
            return Ok(false);
        }
        self.part_from_a_copy(place.as_ref())?;
        // What changed here, worked out with the index held; sent without it. (A campus
        // that only takes still says what it holds in use: a delete at the campus that
        // publishes warns about it.)
        // (The library's changes up to here are sent by this pass: one made from now on
        // is said to be pending until the next.)
        let sent_seq = index.lock_ok().seq();
        let outs: Vec<(String, Out)> = {
            let ix = index.lock_ok();
            let st = self.state.lock_ok();
            st.links
                .iter()
                .map(|(t, l)| {
                    let out = outgoing(&ix, t, l, &st);
                    let out = if l.mode.sends() {
                        out
                    } else {
                        Out {
                            about: out.about,
                            said: out.said,
                            ..Out::default()
                        }
                    };
                    (t.clone(), out)
                })
                .collect()
        };
        let sent_tops: BTreeSet<String> = outs.iter().map(|(t, _)| t.clone()).collect();
        let campus = self.state.lock_ok().campus.clone();
        let mut dirty = false;
        for (top, out) in outs {
            let next = self.state.lock_ok().links.get(&top).map_or(0, |l| l.next);
            let mut n = next;
            if !out.records.is_empty() {
                // (Never a number already there: a send cut short, or a state kept from
                // before, would write over a batch other campuses have read and passed.)
                let dir = format!("{top}/c/{campus}");
                if let Some(t) = place
                    .list(&dir)?
                    .iter()
                    .filter_map(|x| x.parse::<u64>().ok())
                    .max()
                {
                    n = n.max(t + 1);
                }
            }
            for chunk in batches(&out.records) {
                place.put(&batch_path(&top, &campus, n), &encode(&Value::from(chunk)))?;
                n += 1;
                // (Kept at once: a failure further on leaves the number taken.)
                if let Some(l) = self.state.lock_ok().links.get_mut(&top) {
                    l.next = n;
                }
            }
            if let Some((_, about)) = &out.about {
                place.put(&format!("{top}/c/{campus}/about"), &encode(about))?;
            }
            let told = out.about.is_some();
            let moved = !out.sets.is_empty() || !out.left.is_empty();
            let mut st = self.state.lock_ok();
            if let Some(l) = st.links.get_mut(&top) {
                l.next = n;
                for (id, h) in out.base {
                    // (Changed again here since its choice: no longer the choice.)
                    if l.chose
                        .get(&id)
                        .is_some_and(|c| h.as_deref() != c["kept"].as_str())
                    {
                        l.chose.remove(&id);
                    }
                    match h {
                        Some(h) => l.base.insert(id, h),
                        None => l.base.remove(&id),
                    };
                }
                for (id, j) in out.sets {
                    match j {
                        Some(j) => {
                            remember(l, &id, &j);
                            l.sets.insert(id, j);
                        }
                        None => {
                            l.sets.remove(&id);
                            l.hist.remove(&id);
                        }
                    };
                }
                if let Some((h, _)) = out.about {
                    l.told = h;
                }
                l.notes.drain(..out.notes.min(l.notes.len()));
                if moved || !l.ev.is_empty() {
                    l.turn += 1;
                }
                // (What was deleted for every campus, and by whom, has been said: what
                // this pass saw only, not a delete made while it sent.)
                for id in &out.said {
                    l.ev.remove(id);
                    l.del.remove(id);
                }
                l.answered.extend(out.answered);
                for (id, kept, as_was) in out.left {
                    l.gone.remove(&id);
                    if let Some(r) = as_was {
                        l.parked.insert(id.clone(), json!({"from": "", "r": r}));
                    }
                    l.left.insert(id, kept);
                }
                dirty |= n != next || told || moved;
            }
        }
        // What the other campuses sent, read without the index held (by a campus that
        // only publishes, only what they hold in use).
        let tops: Vec<(String, BTreeMap<String, u64>, bool)> = self
            .state
            .lock_ok()
            .links
            .iter()
            .map(|(t, l)| (t.clone(), l.read.clone(), l.mode.takes()))
            .collect();
        // Each campus's `seen` (when it was last here) read, and this campus's written, at
        // most every [`SEEN_EVERY`].
        let now = now_ms();
        let due = |at: u64| now.saturating_sub(at) >= SEEN_EVERY.as_millis() as u64;
        let (seen_at, put_seen) = {
            let st = self.state.lock_ok();
            let at: BTreeMap<String, BTreeMap<String, u64>> = st
                .links
                .iter()
                .map(|(t, l)| {
                    let at = l.seen.iter().map(|(c, (_, at))| (c.clone(), *at));
                    (t.clone(), at.collect::<BTreeMap<_, _>>())
                })
                .collect();
            let put: BTreeSet<String> = st
                .links
                .iter()
                .filter(|(_, l)| due(l.seen_put))
                .map(|(t, _)| t.clone())
                .collect();
            (at, put)
        };
        let mut came: Vec<(String, Incoming)> = Vec::new();
        for (top, read, takes) in tops {
            let mut inc = Incoming::default();
            for c in place.list(&format!("{top}/c"))? {
                if c == campus {
                    continue;
                }
                let dir = format!("{top}/c/{c}");
                if seen_at
                    .get(&top)
                    .and_then(|s| s.get(&c))
                    .is_none_or(|at| due(*at))
                {
                    let seen = place
                        .get(&format!("{dir}/seen"))?
                        .and_then(|b| std::str::from_utf8(&b).ok()?.trim().parse::<u64>().ok());
                    inc.seen.push((c.clone(), seen));
                }
                if !takes {
                    let about = place.get(&format!("{dir}/about"))?.and_then(|b| decode(&b));
                    inc.campuses.push((c, VecDeque::new(), None, about));
                    continue;
                }
                let after = read.get(&c).copied();
                let mut nums: Vec<u64> = place
                    .list(&dir)?
                    .iter()
                    .filter_map(|n| n.parse::<u64>().ok())
                    .filter(|n| after.is_none_or(|a| *n > a))
                    .collect();
                nums.sort_unstable();
                let mut whole = Whole::default();
                let mut last = after;
                for n in nums {
                    // (Batches are written whole: one missing is one not there yet.)
                    let Some(b) = place.get(&format!("{dir}/{n:012}"))? else {
                        break;
                    };
                    let Some(Value::Array(rs)) = decode(&b) else {
                        idn_open_protocol::log::log(&format!(
                            "library: sync: {dir}/{n:012} can't be read: left out"
                        ));
                        // (What was half here can no longer be finished.)
                        whole.open = None;
                        whole.batch(Vec::new());
                        last = Some(n);
                        continue;
                    };
                    if whole.batch(rs) {
                        last = Some(n);
                    }
                }
                let recs = whole.recs;
                let about = place.get(&format!("{dir}/about"))?.and_then(|b| decode(&b));
                inc.campuses.push((c, recs, last, about));
            }
            if put_seen.contains(&top) {
                place.put(
                    &format!("{top}/c/{campus}/seen"),
                    now_ms().to_string().as_bytes(),
                )?;
                inc.seen_put = true;
            }
            came.push((top, inc));
        }
        let passed: Vec<String> = came.iter().map(|(t, _)| t.clone()).collect();
        let mut ix = index.lock_ok();
        let mut st = self.state.lock_ok();
        let mut changed = false;
        let at = now_ms();
        for (top, mut inc) in came {
            let Some(l) = st.links.get_mut(&top) else {
                continue;
            };
            // (Kept in memory only: an idle pass writes nothing.)
            for (c, seen) in inc.seen.drain(..) {
                l.seen.insert(c, (seen, now));
            }
            if inc.seen_put {
                l.seen_put = now;
            }
            // (Kept again only when something came or a campus said something new: when
            // is noted per campus.)
            for (c, recs, last, about) in &inc.campuses {
                let new = !recs.is_empty()
                    || (last.is_some() && l.read.get(c) != last.as_ref())
                    || about.as_ref().is_some_and(|a| l.far.get(c) != Some(a));
                if new {
                    l.news.insert(c.clone(), at);
                    dirty = true;
                }
            }
            // An item this campus left, put back from the trash: taken again.
            let back: Vec<String> = l
                .left
                .iter()
                .filter(|(id, k)| k["what"] == "item" && ix.items.contains_key(*id))
                .map(|(id, _)| id.clone())
                .collect();
            if !back.is_empty() {
                rejoin(&mut ix, &top, &campus, l, &back);
                changed = true;
                dirty = true;
            }
            // A media item taken out of a set here only, put into the set again here or
            // no longer in the set as agreed (the set gone too): nothing to keep of it.
            let n = l.left.len();
            let agreed = &l.sets;
            l.left.retain(|_, k| {
                if k["what"] != "set_item" {
                    return true;
                }
                let (Some(s), Some(i)) = (k["set"].as_str(), k["item"].as_str()) else {
                    return false;
                };
                let here = ix
                    .sets
                    .get(s)
                    .is_some_and(|set| !set.items.iter().any(|x| ix.resolve(x) == i));
                here && agreed
                    .get(s)
                    .is_some_and(|a| strs(&a["items"]).iter().any(|x| x == i))
            });
            if l.left.len() != n {
                l.turn += 1;
                dirty = true;
            }
            changed |= take_in(&mut ix, &top, &campus, l, inc);
            // (Two campuses moved a set at once, each under another parent: listed only
            // under the parent its merge gave it.)
            changed |= one_parent(&mut ix, &top, l);
        }
        if changed || dirty {
            // Marks other campuses hold: a delete here warns about them.
            ix.far_marks = far_marks(&st);
            ix.far_gone = far_gone(&st);
            ix.campus_names = campus_names(&st);
        } else if ix.campus_names.is_empty() {
            // (The first pass after a start: what the state kept is told to the index,
            // also when nothing changed.)
            ix.far_marks = far_marks(&st);
            ix.far_gone = far_gone(&st);
            ix.campus_names = campus_names(&st);
        }
        dirty |= settle_fetches(&ix, &mut st);
        for t in &passed {
            if let Some(l) = st.links.get_mut(t) {
                l.last_pass = Some(at);
                l.passes += 1;
                if sent_tops.contains(t) {
                    l.sent_seq = Some(sent_seq);
                }
            }
        }
        drop(st);
        // (The index first: the sync's state never says more was agreed than the index
        // holds, or a stop between the two would send the older versions on as new.)
        if changed {
            done(&ix);
        }
        if dirty {
            self.save(&self.state.lock_ok());
        }
        Ok(changed)
    }

    /// One round of the files: this campus's files the place hasn't got sent, the files
    /// of items here only as entries fetched (each checked by its SHA-256). Whether any
    /// file came.
    pub fn files_step(&self, index: &Mutex<Index>, done: &dyn Fn(&Index)) -> io::Result<bool> {
        let Some(place) = self.place() else {
            return Ok(false);
        };
        let _one = self.moving.lock_ok();
        if !place.in_hours() {
            return Ok(false);
        }
        // Sent: files of synced items not in the place yet.
        let ups: Vec<(String, String, PathBuf)> = {
            let ix = index.lock_ok();
            let st = self.state.lock_ok();
            let mut ups = Vec::new();
            for (top, l) in st.links.iter().filter(|(_, l)| l.mode.sends()) {
                let wants: BTreeSet<&str> = l
                    .far
                    .values()
                    .flat_map(|a| a["wants"].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .collect();
                for id in link_items(&ix, &descendants(&ix, top)) {
                    let Some(e) = ix.items.get(&id) else { continue };
                    let Some(sha) = &e.sha256 else { continue };
                    if e.away || l.files.contains(sha) || l.fetch.contains_key(&id) {
                        continue;
                    }
                    // (Over the size limit: sent only once another campus asks for it.)
                    if ix.too_big_to_sync(e.size) && !wants.contains(sha.as_str()) {
                        continue;
                    }
                    if let Some(f) = ix.full(&e.path) {
                        ups.push((top.clone(), sha.clone(), f));
                    }
                }
            }
            ups
        };
        let mut dirty = false;
        // (One file that fails doesn't hold up the others: the first failure is answered
        // once every file was tried.)
        let mut failed: Option<io::Error> = None;
        let stopping = || self.stopping.load(std::sync::atomic::Ordering::Relaxed);
        for (top, sha, file) in ups {
            if stopping() {
                break;
            }
            let path = format!("{top}/f/{sha}");
            let sent = place.exists(&path).and_then(|there| {
                if there {
                    Ok(())
                } else {
                    place.upload(&file, &path)
                }
            });
            if let Err(e) = sent {
                failed.get_or_insert(e);
                continue;
            }
            if let Some(l) = self.state.lock_ok().links.get_mut(&top) {
                l.files.insert(sha);
            }
            dirty = true;
        }
        // Fetched: one at a time, checked, then put in place with the index held.
        let downs: Vec<(String, String, String)> = {
            let st = self.state.lock_ok();
            st.links
                .iter()
                .flat_map(|(t, l)| {
                    l.fetch
                        .iter()
                        .map(|(id, f)| (t.clone(), id.clone(), f.sha256.clone()))
                })
                .collect()
        };
        let mut came = false;
        for (top, id, sha) in downs {
            if stopping() {
                break;
            }
            let path = format!("{top}/f/{sha}");
            // (Not sent yet by the campus that has it: asked for, and tried again later.)
            let there = place.exists(&path);
            if let Ok(&there) = there.as_ref()
                && let Some(l) = self.state.lock_ok().links.get_mut(&top)
            {
                dirty |= if there {
                    l.missing.remove(&sha)
                } else {
                    l.missing.insert(sha.clone())
                };
            }
            match there {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    failed.get_or_insert(e);
                    continue;
                }
            }
            let (need, kind) = index
                .lock_ok()
                .items
                .get(&id)
                .map_or((0, String::new()), |e| (e.size, e.kind.clone()));
            if !self.room(index, need) {
                if let Some(f) = self
                    .state
                    .lock_ok()
                    .links
                    .get_mut(&top)
                    .and_then(|l| l.fetch.get_mut(&id))
                {
                    f.why = "no room on the library's disk".into();
                }
                dirty = true;
                continue;
            }
            std::fs::create_dir_all(&self.incoming)?;
            let part = self.incoming.join(format!("{sha}.part"));
            let got = place
                .download(&path, &part)
                .and_then(|()| index::sha256_of(&part, 0));
            let why = match got {
                Ok(s) if s == sha => None,
                Ok(_) => Some("its bytes didn't match its SHA-256".to_owned()),
                Err(e) => Some(e.to_string()),
            };
            // (A font's names read from the file it fetched, before the index is held.)
            let font = if why.is_none() {
                crate::filekinds::names_if_font(&kind, &part)
            } else {
                None
            };
            let mut ix = index.lock_ok();
            let mut st = self.state.lock_ok();
            let Some(l) = st.links.get_mut(&top) else {
                continue;
            };
            if let Some(why) = why {
                let _ = std::fs::remove_file(&part);
                if let Some(f) = l.fetch.get_mut(&id) {
                    f.why = why;
                }
                dirty = true;
                continue;
            }
            match place_file(&mut ix, &id, &sha, &part, font) {
                Ok(true) => {
                    // (It came from the place: there to fetch again if let go of.)
                    l.files.insert(sha.clone());
                    l.fetch.remove(&id);
                    st.wanted.remove(&id);
                    came = true;
                }
                // (The item changed meanwhile: its new bytes are fetched instead.)
                Ok(false) => {
                    let _ = std::fs::remove_file(&part);
                    if l.fetch.get(&id).is_some_and(|f| f.sha256 == sha) {
                        l.fetch.remove(&id);
                    }
                }
                // (Fetched whole again at the next try: not kept meanwhile.)
                Err(e) => {
                    let _ = std::fs::remove_file(&part);
                    if let Some(f) = l.fetch.get_mut(&id) {
                        f.why = e;
                    }
                }
            }
            dirty = true;
            drop(st);
            if came {
                done(&ix);
            }
        }
        if dirty {
            self.save(&self.state.lock_ok());
        }
        match failed {
            Some(e) if !came => Err(e),
            _ => Ok(came),
        }
    }
}
