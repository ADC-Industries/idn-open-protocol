//! The sync of a library: opening it, its settings and status, and its calls on the library.

use super::*;

/// Sync of a library's chosen sets: [`SetSync::step`] for the index's changes (every few
/// seconds), [`SetSync::files_step`] for the files' bytes (on a thread of its own: a big file
/// doesn't hold up the index's changes).
pub struct SetSync {
    pub(super) file: PathBuf,
    pub(super) incoming: PathBuf,
    pub(super) state: Mutex<State>,
    pub(super) place: Mutex<Option<Arc<dyn Place>>>,
    /// One step of each kind at a time.
    pub(super) stepping: Mutex<()>,
    pub(super) moving: Mutex<()>,
    /// The library's folder.
    pub(super) dir: PathBuf,
    /// Bytes kept free on the library's disk: a file is fetched only with room for it
    /// beyond them (on-demand: unpinned files let go of first). 0: not looked at.
    pub(super) keep_free: std::sync::atomic::AtomicU64,
    /// The library is closing: file transfers stop between files (a folder place's
    /// within the one under way).
    pub(super) stopping: Arc<std::sync::atomic::AtomicBool>,
    /// When the place's sets were last asked for (Unix seconds): a campus that syncs
    /// nothing yet is given its place for a while, to choose a set to take.
    pub(super) asked: std::sync::atomic::AtomicU64,
}

impl SetSync {
    /// The sync of the library at `dir`: its state read back (a fresh one: a new campus
    /// id, named `name`).
    pub fn open(dir: &Path, name: &str) -> SetSync {
        let file = dir.join(META_DIR).join(STATE_FILE);
        let mut st = match idn_common::fsutil::load_saved(&file, |b| {
            serde_json::from_slice::<Value>(b)
                .ok()
                .map(|v| State::from_json(&v))
        }) {
            Ok(Some(st)) => st,
            Ok(None) => State::default(),
            Err(e) => {
                idn_open_protocol::log::log(&format!("library: sync: {e}"));
                State::default()
            }
        };
        if st.campus.is_empty() {
            st.campus = index::new_id();
        }
        if st.name.is_empty() {
            st.name = name.to_owned();
        }
        // (Files left on their way in by a stop: each is fetched whole again.)
        let incoming = dir.join(META_DIR).join(INCOMING_DIR);
        for f in std::fs::read_dir(&incoming).into_iter().flatten().flatten() {
            if f.file_name().to_string_lossy().ends_with(".part") {
                let _ = std::fs::remove_file(f.path());
            }
        }
        SetSync {
            file,
            incoming,
            state: Mutex::new(st),
            place: Mutex::new(None),
            stepping: Mutex::new(()),
            moving: Mutex::new(()),
            dir: dir.to_owned(),
            keep_free: std::sync::atomic::AtomicU64::new(0),
            stopping: Arc::default(),
            asked: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Bytes to keep free on the library's disk (0: not looked at).
    pub fn set_keep_free(&self, bytes: u64) {
        self.keep_free
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether `need` more bytes fit on the library's disk beyond what is kept free;
    /// on-demand, unpinned files let go of to make room ([`let_go`]).
    pub(super) fn room(&self, index: &Mutex<Index>, need: u64) -> bool {
        let keep = self.keep_free.load(std::sync::atomic::Ordering::Relaxed);
        if keep == 0 {
            return true;
        }
        let fits = || {
            idn_open_protocol::diag::free_space(&self.dir)
                .is_none_or(|(free, _)| free >= need.saturating_add(keep))
        };
        if fits() {
            return true;
        }
        let mut ix = index.lock_ok();
        let st = self.state.lock_ok();
        let n = let_go(&mut ix, &st, &fits);
        if n > 0 {
            idn_open_protocol::log::log(&format!(
                "library: sync: {n} unpinned files let go of to make room (still listed, \
                 fetched again when asked for)"
            ));
        }
        fits()
    }

    /// The place to sync through (`None`: none, nothing synced).
    pub fn set_place(&self, place: Option<Arc<dyn Place>>) {
        *self.place.lock_ok() = place;
    }

    /// The place given, else the folder set ([`SetSync::set_options`]).
    pub(super) fn place(&self) -> Option<Arc<dyn Place>> {
        if let Some(p) = self.place.lock_ok().clone() {
            return Some(p);
        }
        let f = self.state.lock_ok().folder.clone();
        (!f.is_empty()).then(|| {
            Arc::new(FolderPlace::new(f).cancelled_by(self.stopping.clone())) as Arc<dyn Place>
        })
    }

    pub(super) fn save(&self, st: &State) {
        let b = serde_json::to_vec(&st.to_json()).unwrap_or_default();
        if let Err(e) = idn_common::fsutil::write_atomic(&self.file, &b) {
            idn_open_protocol::log::log(&format!("library: sync: {}: {e}", self.file.display()));
        }
    }

    /// This campus's name (shown at the others) and whether index changes wait for the
    /// place's hours (`false`: all day).
    /// `folder`: a plain folder (a full path) as the place when no other is given ("":
    /// none).
    pub fn set_options(
        &self,
        name: Option<&str>,
        index_in_hours: Option<bool>,
        folder: Option<&str>,
        on_demand: Option<bool>,
    ) -> Result<(), String> {
        if let Some(f) = folder
            && !f.is_empty()
            && !(Path::new(f).is_absolute() && Path::new(f).is_dir())
        {
            return Err(format!("folder: {f}: not a folder (a full path)"));
        }
        let mut st = self.state.lock_ok();
        if let Some(f) = folder {
            st.folder = f.to_owned();
        }
        if let Some(n) = name.filter(|n| !n.trim().is_empty()) {
            st.name = n.trim().chars().take(64).collect();
            // (Said again at the next step.)
            for l in st.links.values_mut() {
                l.told.clear();
            }
        }
        if let Some(h) = index_in_hours {
            st.index_in_hours = h;
        }
        if let Some(o) = on_demand {
            st.on_demand = o;
        }
        self.save(&st);
        Ok(())
    }

    /// Syncs top-level set `set` (`mode`), or stops (`None`: its state forgotten, the
    /// items stay). A set sent from here must be a top-level set here; one only taken
    /// may not be here yet (it comes).
    pub fn link(&self, ix: &Index, set: &str, mode: Option<Mode>) -> Result<(), String> {
        self.link_with(ix, set, mode, None)
    }

    /// As [`link`](Self::link), with whether deletes stay local (`Some(true)`: one made at
    /// another campus deletes nothing here and one made here nothing elsewhere;
    /// `Some(false)`: they travel; `None`: as it is, local for a set newly synced).
    pub fn link_with(
        &self,
        ix: &Index,
        set: &str,
        mode: Option<Mode>,
        local: Option<bool>,
    ) -> Result<(), String> {
        let mut st = self.state.lock_ok();
        let Some(mode) = mode else {
            st.links.remove(set);
            self.save(&st);
            return Ok(());
        };
        if set.len() != 16 || !set.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("set: a set's id".into());
        }
        match ix.sets.get(set) {
            Some(s) if s.parent.is_some() => {
                return Err("only a top-level set is synced (the sets under it go with it)".into());
            }
            None if mode.sends() && !mode.takes() => return Err("no such set".into()),
            _ => {}
        }
        let new = !st.links.contains_key(set);
        let l = st.links.entry(set.to_owned()).or_default();
        l.turn += 1;
        l.mode = mode;
        // (Said as pending until the next pass.)
        l.sent_seq = None;
        if let Some(local) = local.or(new.then_some(true)) {
            l.local = local;
        }
        self.save(&st);
        Ok(())
    }

    /// Leaves set `set`, under a synced top-level set, out of the sync here (`with`
    /// false: nothing of it or of the sets under it is sent or taken), or takes it along
    /// again as its parent (what the others changed meanwhile merged in).
    pub fn child(&self, ix: &mut Index, set: &str, with: bool) -> Result<(), String> {
        let mut st = self.state.lock_ok();
        let me = st.campus.clone();
        let top = st
            .links
            .keys()
            .find(|t| t.as_str() != set && under_top(ix, t, set))
            .cloned()
            .ok_or("set: a set under a synced set")?;
        let l = st.links.get_mut(&top).expect("found");
        l.turn += 1;
        l.sent_seq = None;
        if with {
            if l.out.remove(set) {
                unpark(ix, &top, &me, l);
            }
        } else {
            l.out.insert(set.to_owned());
        }
        self.save(&st);
        Ok(())
    }

    /// Whether set `id` may be moved under set `to` (`None`: to the top level) as far as
    /// the sync goes: a synced top-level set stays at the top level (stop its sync
    /// first), and a set inside a synced set's tree stays inside that tree (anywhere in
    /// it). A set from outside may go into a synced tree (it travels from then on), and a
    /// set not synced moves freely. Kept where it is: always.
    pub fn may_move(&self, ix: &Index, id: &str, to: Option<&str>) -> Result<(), String> {
        let Some(set) = ix.sets.get(id) else {
            return Ok(());
        };
        if set.parent.as_deref() == to {
            return Ok(());
        }
        let st = self.state.lock_ok();
        if to.is_some() && st.links.contains_key(id) {
            return Err(format!(
                "\"{}\" is synced with other campuses as a top-level set; it can't be moved \
                 under another set (stop its sync first)",
                set.name
            ));
        }
        for top in st.links.keys() {
            if top != id && under_top(ix, top, id) && !to.is_some_and(|p| under_top(ix, top, p)) {
                let top_name = ix.sets.get(top).map_or(top.as_str(), |t| t.name.as_str());
                return Err(format!(
                    "\"{}\" is part of the synced set \"{top_name}\"; it can only be moved \
                     inside it",
                    set.name
                ));
            }
        }
        Ok(())
    }

    /// What was just deleted here (`ids`: items, sets, entries, folders) is deleted for
    /// every campus: sent as a delete that travels, whatever this campus's own deletes
    /// do. What a campus does with it is that campus's choice
    /// ([`take_everywhere`](Self::take_everywhere)).
    pub fn everywhere(&self, ids: &[String]) {
        self.deleted_by(ids, "", true);
    }

    /// What was just deleted here (`ids`: items, sets, entries, folders) by `by` (as the
    /// trash's `by`; "" not known), for every campus when `everywhere`
    /// ([`everywhere`](Self::everywhere)). Kept for the next pass, which says it with the
    /// delete, in each synced set that agreed the thing with the other campuses only (one
    /// in no synced set: nothing to say). Called with the index held, so no pass sees the
    /// delete before this.
    pub fn deleted_by(&self, ids: &[String], by: &str, everywhere: bool) {
        let mut st = self.state.lock_ok();
        let at = now_ms();
        let mut any = false;
        for l in st.links.values_mut() {
            let mine: Vec<&String> = ids.iter().filter(|i| l.agreed(i)).collect();
            if mine.is_empty() {
                continue;
            }
            any = true;
            l.turn += 1;
            for id in mine {
                if !by.is_empty() {
                    l.del.insert(id.clone(), json!({"by": by, "at": at}));
                }
                if everywhere {
                    l.ev.insert(id.clone());
                }
            }
        }
        if any {
            self.save(&st);
        }
    }

    /// Whether a delete another campus made for every campus is taken in synced set
    /// `set` here (the thing into this campus's trash, unless it is used here) or
    /// refused (kept as this campus's own).
    pub fn take_everywhere(&self, set: &str, accept: bool) -> Result<(), String> {
        let mut st = self.state.lock_ok();
        let l = st.links.get_mut(set).ok_or("set: a synced set")?;
        l.turn += 1;
        l.refuse = !accept;
        self.save(&st);
        Ok(())
    }

    /// Takes again what this campus deleted in synced set `set` while deletes stayed
    /// local (`ids`), as the other campuses have it now. How many were.
    pub fn rejoin(&self, ix: &mut Index, set: &str, ids: &[String]) -> Result<usize, String> {
        let mut st = self.state.lock_ok();
        let me = st.campus.clone();
        let l = st.links.get_mut(set).ok_or("set: a synced set")?;
        let n = rejoin(ix, set, &me, l, ids);
        self.save(&st);
        Ok(n)
    }

    /// What this campus deleted in synced set `set` while deletes stayed local, and the
    /// others may still have: `[{"id", "what": "item"|"set"|"entry"|"folder"|"set_item",
    /// "name", "at", "by", "everywhere"}]` (a media item taken out of a set here only: with
    /// `"set"` and `"item"`, its id both). A thing is listed from the pass after its delete.
    pub fn left(&self, set: &str) -> Result<Vec<Value>, String> {
        let st = self.state.lock_ok();
        let l = st.links.get(set).ok_or("set: a synced set")?;
        Ok(l.left
            .iter()
            .map(|(id, k)| {
                let mut v = json!({"id": id, "what": k["what"], "name": k["name"], "at": k["at"]});
                // (Who deleted it, when known; a delete kept here is never for every
                // campus.)
                v["by"] = k["by"].clone();
                v["everywhere"] = json!(false);
                // (A media item taken out of a set here only: which set, which item.)
                if k["what"] == "set_item" {
                    v["set"] = k["set"].clone();
                    v["item"] = k["item"].clone();
                }
                v
            })
            .collect())
    }

    /// What sync deleted here in synced set `set`, another campus's delete taken in, the
    /// newest last (at most [`DELETED_KEPT`]): `[{"id", "what":
    /// "item"|"set"|"entry"|"folder", "name", "at", "by", "campus", "everywhere"}]` (`at`:
    /// when that campus deleted it, as it said, else when it came here; `by`: who deleted
    /// it there, `null` when not said; `campus`: that campus's id).
    pub fn deleted_here(&self, set: &str) -> Result<Vec<Value>, String> {
        let st = self.state.lock_ok();
        let l = st.links.get(set).ok_or("set: a synced set")?;
        Ok(l.deleted.iter().cloned().collect())
    }

    /// How set `set` is synced, if it is.
    pub fn mode(&self, set: &str) -> Option<Mode> {
        self.state.lock_ok().links.get(set).map(|l| l.mode)
    }

    /// What stays here that other campuses no longer have, for the index to answer with
    /// (kept there after a change made through this, as a step keeps it).
    pub fn tell_gone(&self, ix: &mut Index) {
        let st = self.state.lock_ok();
        ix.far_gone = far_gone(&st);
        ix.campus_names = campus_names(&st);
    }

    /// The campuses that no longer have item, set or entry `id`, deletes staying local
    /// (`[{"campus", "name", "at", "by", "everywhere", "kept"}]`: since when, who deleted
    /// it there, whether for every campus, why it is kept here); `None`: every campus has
    /// it.
    pub fn gone_at(&self, id: &str) -> Option<Value> {
        let st = self.state.lock_ok();
        st.links.values().find_map(|l| l.gone_at(id))
    }

    /// Whether the bytes `sha` of item `id`, not here, can no longer come: not in the
    /// place, and every other campus has let the item go.
    pub fn unavailable(&self, id: &str, sha: &str) -> bool {
        let st = self.state.lock_ok();
        st.links.values().any(|l| l.unavailable(id, sha))
    }

    /// The synced sets with their state: `{"campus", "name", "index_in_hours", "folder",
    /// "on_demand", "place" (whether there is one), "sets":
    /// [{"set", "mode", "last_pass", "campuses": [{"id", "name", "last_seen",
    /// "last_news"}], "fetching", "failed", "needs_choice"}]}`. `last_pass`: when this
    /// campus last finished a pass of the set without an error (Unix ms, this campus's
    /// clock; `null` until the first since the library started). `last_seen`: when that
    /// campus was last at the place, by its own clock, as it writes it at most every
    /// [`SEEN_EVERY`] (`null` until read). `last_news`: when something new from that
    /// campus was last read here (this campus's clock). Per set too: `passes`, how many
    /// passes of it finished without an error since the library started; `to_send`,
    /// whether something made here may not have been sent yet (until a pass sends it),
    /// and `pending`, about how many changes ([`status_at`](Self::status_at)).
    pub fn status(&self) -> Value {
        self.status_of(None)
    }

    /// [`status`](Self::status) with the library's change number now ([`Index::seq`]):
    /// `pending` then counts the library's changes since the set's last pass too (an
    /// upper bound: a change outside the set counts as well), and the sync's own waiting
    /// (deletes for every campus, notes, this campus's name to say again); `to_send` is
    /// `pending > 0`. A pass that took in another campus's changes leaves `to_send` true
    /// until the next one (what the merge made may have to go back).
    pub fn status_at(&self, seq: u64) -> Value {
        self.status_of(Some(seq))
    }

    pub(super) fn status_of(&self, seq: Option<u64>) -> Value {
        let st = self.state.lock_ok();
        let sets: Vec<Value> = st
            .links
            .iter()
            .map(|(id, l)| {
                let campuses: Vec<Value> = l
                    .far
                    .iter()
                    .map(|(c, a)| {
                        json!({"id": c, "name": a["name"],
                            "last_seen": l.seen.get(c).and_then(|(s, _)| *s),
                            "last_news": l.news.get(c)})
                    })
                    .collect();
                let unavailable = l
                    .fetch
                    .iter()
                    .filter(|(i, f)| l.unavailable(i, &f.sha256))
                    .count();
                let pending = pending(l, seq);
                json!({"set": id, "mode": l.mode.name(), "last_pass": l.last_pass,
                    "passes": l.passes, "to_send": pending > 0, "pending": pending,
                    "campuses": campuses,
                    "fetching": l.fetch.len() - unavailable,
                    "failed": l.fetch.values().filter(|f| !f.why.is_empty()).count(),
                    "needs_choice": l.choices.keys().collect::<Vec<_>>(),
                    "deletes": if l.local { "local" } else { "travel" },
                    "everywhere": if l.refuse { "refuse" } else { "accept" },
                    "left": l.left.len(), "gone_elsewhere": l.gone.len(),
                    "unavailable": unavailable, "out": l.out})
            })
            .collect();
        json!({"campus": st.campus, "name": st.name, "index_in_hours": st.index_in_hours,
            "folder": st.folder, "on_demand": st.on_demand,
            "place": self.place.lock_ok().is_some() || !st.folder.is_empty(),
            "sets": sets})
    }

    /// Item `id`'s state here as sync sees it: `fetching {"why"?}` while its bytes come,
    /// `needs_choice` when another campus's version waits; `None`: nothing to say (the
    /// item says `local` or `not_local` itself).
    /// Whether item `id`'s new bytes are still on their way in (its file here is still
    /// the one before, its SHA-256 in the index already the new one's).
    pub fn bytes_pending(&self, id: &str) -> bool {
        self.state
            .lock_ok()
            .links
            .values()
            .any(|l| l.fetch.contains_key(id))
    }

    pub fn item_state(&self, id: &str) -> Option<Value> {
        let st = self.state.lock_ok();
        for l in st.links.values() {
            if l.choices.contains_key(id) {
                return Some(json!({"state": "needs_choice"}));
            }
            if let Some(f) = l.fetch.get(id) {
                if l.unavailable(id, &f.sha256) {
                    return Some(json!({"state": "not_local", "unavailable": true}));
                }
                return Some(if f.why.is_empty() {
                    json!({"state": "fetching"})
                } else {
                    json!({"state": "failed", "why": f.why})
                });
            }
        }
        None
    }

    /// The other campus's version of item `id` waiting for a choice, if any.
    pub fn choice(&self, id: &str) -> Option<Value> {
        let st = self.state.lock_ok();
        st.links.values().find_map(|l| l.choices.get(id).cloned())
    }

    /// Settles item `id`'s choice: `theirs` takes the other campus's version, else this
    /// campus's stays. Either is sent on as the item's state from now on, and settles a
    /// choice waiting at the other campus. Two campuses choosing otherwise at once (each
    /// its own, or each the other's): the choice of the campus with the lower id holds at
    /// both, told `chosen` with `"by"` where it replaces this campus's.
    pub fn choose(&self, ix: &mut Index, id: &str, theirs: bool) -> Result<(), String> {
        let mut st = self.state.lock_ok();
        let Some((top, c)) = st
            .links
            .iter()
            .find_map(|(t, l)| Some((t.clone(), l.choices.get(id)?.clone())))
        else {
            return Err("nothing to choose for that item".into());
        };
        let l = st.links.get_mut(&top).expect("found");
        l.turn += 1;
        l.choices.remove(id);
        let mine = ix.items.get(id).map(|e| hash(&item_json(e)));
        let other = hash(&c["now"]);
        if theirs {
            put_item(ix, l, id, &c);
            // (Sent on as made against this campus's version.)
            match &mine {
                Some(h) => l.base.insert(id.to_owned(), h.clone()),
                None => l.base.remove(id),
            };
            let kept = ix.items.get(id).map(|e| hash(&item_json(e)));
            if let (Some(h), Some(k)) = (mine, kept) {
                l.chose
                    .insert(id.to_owned(), json!({"kept": k, "other": h}));
            }
        } else {
            // (Sent on as made against theirs.)
            l.base.insert(id.to_owned(), other.clone());
            if let Some(h) = mine {
                l.chose
                    .insert(id.to_owned(), json!({"kept": h, "other": other}));
            }
        }
        ix.tell("chosen", id, Some(json!({"theirs": theirs})));
        // (Kept by the caller once the index is: [`SetSync::save_state`].)
        Ok(())
    }

    /// The sync's state written (after the index it goes with).
    pub fn save_state(&self) {
        self.save(&self.state.lock_ok());
    }

    /// Whether the place's sets were asked for within [`LOOKING_FOR`] (a campus choosing
    /// a set to take needs its place before it syncs any).
    pub fn looking(&self) -> bool {
        let at = self.asked.load(std::sync::atomic::Ordering::Relaxed);
        at > 0 && idn_common::epoch::secs().saturating_sub(at) < LOOKING_FOR.as_secs()
    }

    /// Whether this library has a place to sync through now.
    pub fn has_place(&self) -> bool {
        self.place().is_some()
    }

    /// The library is closing: file transfers stop after the one under way (a folder
    /// place's, and one whose place can cancel, within it).
    pub fn stop(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(p) = self.place() {
            p.cancel();
        }
    }
}

/// About how many changes made here link `l` has not sent yet ([`SetSync::status_at`]):
/// with the library's change number `seq` now, its changes since the set's last pass
/// too. 0: nothing to send.
pub(super) fn pending(l: &Link, seq: Option<u64>) -> u64 {
    let mut n = 0;
    if l.mode.sends() {
        n += (l.notes.len() + l.ev.len()) as u64;
        if let (Some(sent), Some(now)) = (l.sent_seq, seq) {
            n += now.saturating_sub(sent);
        }
    }
    // (No pass yet since the start or the link's change, or this campus's name to say
    // again.)
    if l.sent_seq.is_none() || l.told.is_empty() {
        n += 1;
    }
    n
}

impl crate::Library {
    /// The sync of chosen sets between campuses ([`crate::kinds::SYNC`]).
    pub fn sync_status(&self) -> io::Result<Value> {
        self.ask_json(crate::kinds::SYNC, b"{}")
    }

    /// Syncs top-level set `set` with the other campuses: `mode` `both`, `publish`, `take`
    /// or `off` (an administrator's token, [`set_admin_token`](Self::set_admin_token)).
    /// The sync as it is now.
    pub fn sync_set(&self, set: &str, mode: &str) -> io::Result<Value> {
        let v = json!({"set": set, "mode": mode});
        self.ask_json(crate::kinds::SYNC, v.to_string().as_bytes())
    }

    /// The sync's options (each `None` left as it is): this campus's name, index changes
    /// only inside the place's hours, a plain folder as the place (`Some("")`: none, the
    /// site's cloud remote then), files held on demand only. An administrator's token. The
    /// sync as it is now.
    pub fn sync_options(
        &self,
        name: Option<&str>,
        index_in_hours: Option<bool>,
        folder: Option<&str>,
        on_demand: Option<bool>,
    ) -> io::Result<Value> {
        let mut v = serde_json::Map::new();
        if let Some(n) = name {
            v.insert("name".into(), json!(n));
        }
        if let Some(h) = index_in_hours {
            v.insert("index_in_hours".into(), json!(h));
        }
        if let Some(f) = folder {
            v.insert("folder".into(), json!(f));
        }
        if let Some(o) = on_demand {
            v.insert("on_demand".into(), json!(o));
        }
        self.ask_json(crate::kinds::SYNC, Value::Object(v).to_string().as_bytes())
    }

    /// The synced sets in the place, to choose one to take ([`crate::kinds::SYNC_PLACE`]).
    pub fn sync_place(&self) -> io::Result<Value> {
        self.ask_json(crate::kinds::SYNC_PLACE, b"{}")
    }

    /// `holder`'s pins on the library's machine when it syncs on-demand: `how` `set`,
    /// `add` or `remove`, items `ids`, sets `sets` and, per set, kinds of entry `kinds`
    /// (the content of those entries only). The holder's count of pins.
    pub fn pins(
        &self,
        holder: &str,
        how: &str,
        ids: &[String],
        sets: &[String],
        kinds: &BTreeMap<String, Vec<String>>,
    ) -> io::Result<usize> {
        let v = json!({"holder": holder, "how": how, "ids": ids, "sets": sets, "kinds": kinds});
        let r = self.ask_json(crate::kinds::PINS, v.to_string().as_bytes())?;
        Ok(r["count"].as_u64().unwrap_or(0) as usize)
    }

    /// `holder`'s pins on the library's machine: `{"count", "ids", "sets", "kinds": {SET:
    /// [kinds]}}`.
    pub fn pinned(&self, holder: &str) -> io::Result<Value> {
        let v = json!({"holder": holder, "how": "list"});
        self.ask_json(crate::kinds::PINS, v.to_string().as_bytes())
    }

    /// One index pass and one files pass of the sync run at once on the library's
    /// machine; the sync's state once they are done ([`crate::kinds::SYNC_NOW`]). An
    /// error when one fails, or when none has finished within `wait` (the pass goes on).
    pub fn sync_now(&self, wait: Duration) -> io::Result<Value> {
        let v = json!({ "wait_s": wait.as_secs().max(1) });
        self.ask_long(crate::kinds::SYNC_NOW, v, wait + Duration::from_secs(10))
    }

    /// Items here only as entries (`not_local`, `too_big` ones too) fetched now: how many
    /// are on their way.
    pub fn fetch_here(&self, ids: &[String]) -> io::Result<usize> {
        let v = json!({ "ids": ids });
        let r = self.ask_json(crate::kinds::FETCH, v.to_string().as_bytes())?;
        Ok(r["fetching"].as_u64().unwrap_or(0) as usize)
    }

    /// Files of synced items let go of on the library's machine when it syncs on demand
    /// ([`crate::kinds::SYNC_LET_GO`]): items `ids` and the items of set `set`; neither,
    /// every synced item. `{"files", "bytes", "kept"}`.
    pub fn sync_let_go(&self, ids: &[String], set: Option<&str>) -> io::Result<Value> {
        let v = json!({"ids": ids, "set": set});
        self.ask_json(crate::kinds::SYNC_LET_GO, v.to_string().as_bytes())
    }

    /// Settles item `id` another campus changed while this one did too: `theirs` takes
    /// the other campus's version. The item as it is now.
    pub fn choose(&self, id: &str, theirs: bool) -> io::Result<Value> {
        let v = json!({"id": id, "take": if theirs { "theirs" } else { "mine" }});
        self.ask_json(crate::kinds::CHOOSE, v.to_string().as_bytes())
    }
}
