//! The sync's requests and its loops on the library's machine.

use super::*;

impl LibraryServer {
    /// The sync's requests by `who` ([`kinds::SYNC`], [`kinds::SYNC_PLACE`],
    /// [`kinds::PINS`], [`kinds::FETCH`], [`kinds::SYNC_LET_GO`], [`kinds::CHOOSE`],
    /// [`kinds::SYNC_NOW`];
    /// `None`: not one of those),
    /// over the site and from a program on the library's machine ([`local`](Self::local))
    /// alike: reading is open to all; a viewer changes nothing kept here; a set synced or
    /// the options changed only once `admin` allows it (checked before anything changes).
    pub(super) fn sync_kinds(
        &self,
        who: &Caller,
        admin: &dyn Fn() -> Result<(), String>,
        kind: &str,
        v: &Value,
    ) -> Option<Result<Value, String>> {
        let strings = |x: &Value| -> Vec<String> {
            x.as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        };
        let viewer = who.role == "viewer";
        Some(match kind {
            kinds::SYNC => self.sync_change(admin, v),
            // (`place` false: none yet; one given by the site's cloud remote comes within a
            // minute of this first ask: ask again then.)
            kinds::SYNC_PLACE => self.sync_in_place(),
            // (With what sync deleted here, another campus's delete taken in.)
            kinds::SYNC_LEFT => {
                let set = v["set"].as_str().unwrap_or("");
                self.sync.left(set).and_then(|l| {
                    let d = self.sync.deleted_here(set)?;
                    Ok(json!({"left": l, "deleted": d}))
                })
            }
            // (`how: "list"`: read only.)
            kinds::PINS if v["how"] == "list" => {
                Ok(self.pinned(v["holder"].as_str().unwrap_or("")))
            }
            kinds::PINS | kinds::FETCH | kinds::SYNC_LET_GO if viewer => {
                Err("a viewer doesn't change what is kept here".into())
            }
            kinds::SYNC_NOW if viewer => Err("a viewer doesn't start the sync's passes".into()),
            kinds::SYNC_NOW => {
                let wait = v["wait_s"].as_u64().unwrap_or(SYNC_NOW_WAIT.as_secs());
                self.sync_now(Duration::from_secs(wait.clamp(1, SYNC_NOW_MOST.as_secs())))
            }
            kinds::FETCH => Ok(json!({ "fetching": self.fetch_here(&strings(&v["ids"])) })),
            kinds::SYNC_LET_GO => self.sync_let_go(&strings(&v["ids"]), v["set"].as_str()),
            kinds::PINS => pin_kinds_of(&v["kinds"]).and_then(|k| {
                self.pins(
                    v["holder"].as_str().unwrap_or(""),
                    v["how"].as_str().unwrap_or(""),
                    &strings(&v["ids"]),
                    &strings(&v["sets"]),
                    &k,
                )
                .map(|n| json!({ "count": n }))
            }),
            kinds::CHOOSE if viewer => Err("a viewer doesn't change items".into()),
            kinds::CHOOSE => match v["take"].as_str() {
                Some("theirs") => Ok(true),
                Some("mine") => Ok(false),
                _ => Err("take: theirs or mine".to_owned()),
            }
            .and_then(|theirs| self.choose(v["id"].as_str().unwrap_or(""), theirs)),
            _ => return None,
        })
    }

    /// [`kinds::SYNC`]: a set synced or not (`set`, `mode`; none given: `both`), the
    /// options (`name`, `index_in_hours`, `folder`, `on_demand`), each change only once
    /// `admin` allows it. The sync as it is then.
    pub(super) fn sync_change(
        &self,
        admin: &dyn Fn() -> Result<(), String>,
        v: &Value,
    ) -> Result<Value, String> {
        let options = !v["name"].is_null()
            || !v["index_in_hours"].is_null()
            || !v["folder"].is_null()
            || !v["on_demand"].is_null();
        if v["set"].is_string() || options {
            admin()?;
        }
        if let Some(set) = v["set"].as_str() {
            let child = self
                .index
                .lock_ok()
                .sets
                .get(set)
                .is_some_and(|s| s.parent.is_some());
            if child {
                // A set under a synced one: left out here, or taken along as its parent.
                let with = match v["mode"].as_str() {
                    Some("off") => false,
                    Some("with") => true,
                    _ => return Err("mode: off or with, for a set under a synced set".into()),
                };
                self.sync_child(set, with)?;
            } else {
                let deletes = match v["deletes"].as_str() {
                    None if v["deletes"].is_null() => None,
                    Some("local") => Some(true),
                    Some("travel") => Some(false),
                    _ => return Err("deletes: local or travel".into()),
                };
                // (No mode given: as it is synced now, else both.)
                let mode = match v["mode"].as_str() {
                    Some(m) => m,
                    None => self.sync.mode(set).map_or("both", crate::sync::Mode::name),
                };
                self.sync_set_with(set, mode, deletes)?;
                // (What a delete made for every campus at another one does here.)
                match v["everywhere"].as_str() {
                    None if v["everywhere"].is_null() => {}
                    Some("accept") => self.sync.take_everywhere(set, true)?,
                    Some("refuse") => self.sync.take_everywhere(set, false)?,
                    _ => return Err("everywhere: accept or refuse".into()),
                }
                if let Some(ids) = v["rejoin"].as_array() {
                    let ids: Vec<String> = ids
                        .iter()
                        .filter_map(|i| i.as_str().map(str::to_owned))
                        .collect();
                    self.sync_rejoin(set, &ids)?;
                }
            }
        }
        if options {
            self.sync_options(
                v["name"].as_str(),
                v["index_in_hours"].as_bool(),
                v["folder"].as_str(),
                v["on_demand"].as_bool(),
            )?;
        }
        Ok(self.sync_status())
    }

    /// The sync of chosen sets with other campuses, as [`kinds::SYNC`] answers it:
    /// `{"campus", "name", "index_in_hours", "folder", "on_demand", "place", "sets":
    /// [{"set", "mode", "last_pass", "campuses": [{"id", "name", "last_seen",
    /// "last_news"}], "fetching", "failed", "needs_choice": [ids]}]}`. Times in Unix ms:
    /// `last_pass`, when this campus last finished a pass of the set without an error
    /// (`null` until the first since the library started), and `last_news`, when
    /// something new from that campus was last read here, are this campus's clock;
    /// `last_seen` is that campus's own clock, as it writes it to the place at most every
    /// 15 minutes (`null` until read here). Per set too: `passes`, how many passes of it
    /// finished without an error since the library started, and `to_send` with `pending`,
    /// whether (and about how many) changes made here are not sent yet.
    pub fn sync_status(&self) -> Value {
        let seq = self.index.lock_ok().seq();
        self.sync.status_at(seq)
    }

    /// One index pass and one files pass of the sync run at once (the loops woken, never
    /// two passes of a kind at the same time), as [`kinds::SYNC_NOW`] asks: the sync's
    /// state ([`sync_status`](Self::sync_status)) once both have finished. An error when
    /// there is no place, when a pass failed, or when they haven't finished within `wait`
    /// (they go on).
    pub fn sync_now(&self, wait: Duration) -> Result<Value, String> {
        if !self.sync.has_place() {
            return Err("sync: no place to sync through yet".into());
        }
        self.sync_wake.ask(wait, &self.stop)?;
        Ok(self.sync_status())
    }

    /// Syncs top-level set `set` with the other campuses: `mode` `both`, `publish`, `take`
    /// or `off` (stops: its state forgotten, its items stay). The sync as it is now. (This
    /// program's own call: over the site, [`kinds::SYNC`] needs an administrator's token.)
    pub fn sync_set(&self, set: &str, mode: &str) -> Result<Value, String> {
        self.sync_set_with(set, mode, None)
    }

    /// As [`sync_set`](Self::sync_set), with whether deletes stay local (`Some(true)`: a
    /// delete at another campus deletes nothing here, one here nothing elsewhere;
    /// `Some(false)`: they travel; `None`: as it is, local for a set newly synced).
    pub fn sync_set_with(
        &self,
        set: &str,
        mode: &str,
        local: Option<bool>,
    ) -> Result<Value, String> {
        let mode = match mode {
            "off" => None,
            m => Some(crate::sync::Mode::of(m).ok_or("mode: both, publish, take or off")?),
        };
        self.sync
            .link_with(&self.index.lock_ok(), set, mode, local)?;
        Ok(self.sync_status())
    }

    /// Leaves set `set`, under a synced top-level set, out of the sync at this campus
    /// (`with` false: nothing of it or of the sets under it is sent or taken), or takes
    /// it along again as its parent. The sync as it is now.
    pub fn sync_child(&self, set: &str, with: bool) -> Result<Value, String> {
        {
            let mut ix = self.index.lock_ok();
            self.sync.child(&mut ix, set, with)?;
            self.sync.tell_gone(&mut ix);
            self.saved(&ix);
        }
        Ok(self.sync_status())
    }

    /// Takes again what this campus deleted in synced set `set` while deletes stayed
    /// local (`ids`: items, sets, entries), as the other campuses have it now. How many
    /// were.
    pub fn sync_rejoin(&self, set: &str, ids: &[String]) -> Result<usize, String> {
        let mut ix = self.index.lock_ok();
        let n = self.sync.rejoin(&mut ix, set, ids)?;
        self.sync.tell_gone(&mut ix);
        self.saved(&ix);
        Ok(n)
    }

    /// What this campus deleted in synced set `set` while deletes stayed local.
    pub fn sync_left(&self, set: &str) -> Result<Vec<Value>, String> {
        self.sync.left(set)
    }

    /// What sync deleted here in synced set `set`, another campus's delete taken in
    /// ([`crate::sync::SetSync::deleted_here`]).
    pub fn sync_deleted(&self, set: &str) -> Result<Vec<Value>, String> {
        self.sync.deleted_here(set)
    }

    /// The sync's options (each `None` left as it is): this campus's name (shown at the
    /// others), index changes only inside the place's hours, a plain folder as the place
    /// (a full path; `Some("")`: none, the place given with
    /// [`set_sync_place`](Self::set_sync_place) then), files held on demand only. The sync
    /// as it is now. (Over the site, an administrator's token.)
    pub fn sync_options(
        &self,
        name: Option<&str>,
        index_in_hours: Option<bool>,
        folder: Option<&str>,
        on_demand: Option<bool>,
    ) -> Result<Value, String> {
        self.sync
            .set_options(name, index_in_hours, folder, on_demand)?;
        Ok(self.sync_status())
    }

    /// The synced sets in the place, to choose one to take, as [`kinds::SYNC_PLACE`]
    /// answers it: `{"sets": [{"set", "name", "campuses": [{"id", "name", "here"?}]}],
    /// "place"}` (a campus's `name` `null` until it has said it; this campus `"here":
    /// true`; `place` false: no place yet).
    pub fn sync_in_place(&self) -> Result<Value, String> {
        self.sync
            .in_place()
            .map(|s| json!({ "sets": s, "place": self.sync.has_place() }))
            .map_err(|e| e.to_string())
    }

    /// `holder`'s pins when the library syncs on demand (kept on this machine, fetched
    /// ahead): `how` `set` (all of them, as given), `add` or `remove`, items `ids`, sets
    /// `sets` (a pinned set's items and the sets under it) and, per set, kinds of entry
    /// `kinds` (only the content of the entries of those kinds in the set and the sets
    /// under it; `remove` with no kinds for a set: all of them). The holder's count of
    /// pins.
    pub fn pins(
        &self,
        holder: &str,
        how: &str,
        ids: &[String],
        sets: &[String],
        kinds: &BTreeMap<String, Vec<String>>,
    ) -> Result<usize, String> {
        self.sync
            .pins(&self.index.lock_ok(), holder, how, ids, sets, kinds)
    }

    /// `holder`'s pins: `{"count", "ids", "sets", "kinds": {SET: [kinds]}}`.
    pub fn pinned(&self, holder: &str) -> Value {
        self.sync.pinned(holder)
    }

    /// Items here only as entries (`not_local`, `too_big` ones too) fetched now: how many
    /// are on their way.
    pub fn fetch_here(&self, ids: &[String]) -> usize {
        self.sync.fetch(&self.index.lock_ok(), ids)
    }

    /// Files of synced items let go of on this machine when the library syncs on demand,
    /// as [`kinds::SYNC_LET_GO`] answers it: items `ids` and the items of set `set` (a
    /// synced set or one under it); neither given, every synced item. `{"files", "bytes",
    /// "kept"}`. Refused when the library keeps a full copy.
    pub fn sync_let_go(&self, ids: &[String], set: Option<&str>) -> Result<Value, String> {
        let mut ix = self.index.lock_ok();
        let r = self.sync.let_go_here(&mut ix, ids, set)?;
        self.saved(&ix);
        Ok(r)
    }

    /// Settles item `id` another campus changed while this one did too (its state
    /// `needs_choice`): `theirs` takes the other campus's version, else this one's stays;
    /// either is sent on. The item as it is now, as [`kinds::CHOOSE`] answers it.
    pub fn choose(&self, id: &str, theirs: bool) -> Result<Value, String> {
        {
            let mut ix = self.index.lock_ok();
            self.sync.choose(&mut ix, id, theirs)?;
            self.saved(&ix);
            self.sync.save_state();
        }
        self.item_json(id).ok_or_else(|| "no such item".into())
    }

    /// Item `id`'s state as sync sees it: `{"state": "fetching"}` while its bytes come,
    /// `{"state": "failed", "why"}`, `{"state": "needs_choice"}`; `None`: nothing to say
    /// (whether its file is here the item says itself).
    pub fn item_state(&self, id: &str) -> Option<Value> {
        self.sync.item_state(id)
    }

    /// The place this library syncs its chosen sets through (a cloud remote; `None`: the
    /// folder its settings name, if any).
    pub fn set_sync_place(&self, place: Option<Arc<dyn crate::sync::Place>>) {
        self.sync.set_place(place);
    }

    /// Whether this library syncs any set through a place it is given: some set synced
    /// (or the place's sets asked for lately, to choose one to take), and no folder named
    /// in its own sync settings (that folder is used then, and a place given would take
    /// its place).
    pub fn syncs_anything(&self) -> bool {
        let st = self.sync.status();
        (st["sets"].as_array().is_some_and(|s| !s.is_empty()) || self.sync.looking())
            && st["folder"].as_str().unwrap_or("").is_empty()
    }
}

/// A pins request's `kinds`: `{SET: [kinds]}` (none given: none).
pub(super) fn pin_kinds_of(v: &Value) -> Result<BTreeMap<String, Vec<String>>, String> {
    const WHAT: &str = "kinds: {SET: [an entry's kind, …]}";
    match v {
        Value::Null => Ok(BTreeMap::new()),
        Value::Object(m) => m
            .iter()
            .map(|(s, k)| -> Result<(String, Vec<String>), &'static str> {
                let k = k.as_array().ok_or(WHAT)?;
                let k = k
                    .iter()
                    .map(|x| x.as_str().map(str::to_owned).ok_or(WHAT))
                    .collect::<Result<Vec<String>, &str>>()?;
                Ok((s.clone(), k))
            })
            .collect::<Result<_, &str>>()
            .map_err(str::to_owned),
        _ => Err(WHAT.into()),
    }
}

/// A request's sync size limit (`sync_max_mb`): `None` when not given; an error out of
/// bounds.
pub(super) fn sync_max_of(v: &Value) -> Result<Option<u64>, String> {
    match v {
        Value::Null => Ok(None),
        v => v
            .as_u64()
            .filter(|mb| *mb <= index::SYNC_MAX_MB_MOST)
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "sync_max_mb: 0 (no limit) or 1 to {}",
                    index::SYNC_MAX_MB_MOST
                )
            }),
    }
}

/// Sync's work ([`crate::sync`]): the index's changes sent within
/// [`SEND_AFTER`](crate::sync::SEND_AFTER) and the place looked at every
/// [`LOOK_EVERY`](crate::sync::LOOK_EVERY) (`files` false), or the files' bytes moved
/// (`files`). A place out of reach is tried again a little later, said once. A pass asked
/// for at once ([`SyncWake`]) runs at once, whatever the times say: the files' after the
/// index's.
pub(super) fn sync_loop(
    lib: std::sync::Weak<LibraryServer>,
    stop: Arc<AtomicBool>,
    files: bool,
    wake: &SyncWake,
) {
    let mut last_look: Option<Instant> = None;
    let mut sent_seq = 0;
    let mut pending: Option<Instant> = None;
    let mut not_before = Instant::now();
    let mut said = String::new();
    while !stop.load(Ordering::Relaxed) {
        let asked = wake.wait(files, Duration::from_millis(500));
        let Some(s) = lib.upgrade() else { return };
        if asked.is_none() && Instant::now() < not_before {
            continue;
        }
        let r = if files {
            not_before = Instant::now() + Duration::from_secs(10);
            s.sync.files_step(&s.index, &|ix| s.saved(ix))
        } else {
            let seq = s.index.lock_ok().seq();
            if seq != sent_seq && pending.is_none() {
                pending = Some(Instant::now());
            }
            let due = asked.is_some()
                || last_look.is_none_or(|t| t.elapsed() >= crate::sync::LOOK_EVERY)
                || pending.is_some_and(|t| t.elapsed() >= crate::sync::SEND_AFTER);
            if !due {
                continue;
            }
            pending = None;
            sent_seq = seq;
            last_look = Some(Instant::now());
            s.sync.step(&s.index, &|ix| s.saved(ix))
        };
        if let Some(n) = asked {
            wake.done(files, n, r.as_ref().err().map(ToString::to_string));
        }
        match r {
            Ok(_) => said.clear(),
            Err(e) => {
                let e = e.to_string();
                if e != said {
                    idn_open_protocol::log::log(&format!("library: sync: {e} (tried again soon)"));
                    said = e;
                }
                not_before = Instant::now() + Duration::from_secs(30);
            }
        }
    }
}

/// Passes of the sync asked for at once ([`LibraryServer::sync_now`]), and how far the
/// sync's two loops have come with them.
#[derive(Default)]
pub(super) struct SyncWake {
    pub(super) now: Mutex<NowAsked>,
    pub(super) moved: Condvar,
}

/// [`SyncWake`]'s numbers: each ask is numbered; a loop's pass serves every ask made
/// before it started.
#[derive(Default)]
pub(super) struct NowAsked {
    /// The newest ask's number.
    pub(super) asked: u64,
    /// The newest ask an index pass, and a files pass after it, has been run for.
    pub(super) index: u64,
    pub(super) files: u64,
    /// The last failed pass run for an ask: the ask's number and why.
    pub(super) failed: Option<(u64, String)>,
}

impl SyncWake {
    /// Waits up to `most` for a pass asked of this loop (`files`: the files', which comes
    /// once the index's for the same ask has run); the newest ask it serves, if one waits.
    pub(super) fn wait(&self, files: bool, most: Duration) -> Option<u64> {
        let due = |n: &NowAsked| {
            let (done, upto) = if files {
                (n.files, n.index)
            } else {
                (n.index, n.asked)
            };
            (upto > done).then_some(upto)
        };
        let mut n = self.now.lock_ok();
        if due(&n).is_none() {
            n = self
                .moved
                .wait_timeout(n, most)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        due(&n)
    }

    /// A pass of this loop (`files`) run for the asks up to `upto` finished (`failed`:
    /// why it didn't).
    pub(super) fn done(&self, files: bool, upto: u64, failed: Option<String>) {
        let mut n = self.now.lock_ok();
        if files {
            n.files = n.files.max(upto);
        } else {
            n.index = n.index.max(upto);
        }
        if let Some(e) = failed {
            n.failed = Some((upto, e));
        }
        self.moved.notify_all();
    }

    /// Asks for a pass of each loop at once and waits up to `most` for both: `Ok` once
    /// they finished, else why not (one failed, or not finished in time).
    pub(super) fn ask(&self, most: Duration, stop: &AtomicBool) -> Result<(), String> {
        let end = Instant::now() + most;
        let mut n = self.now.lock_ok();
        n.asked += 1;
        let want = n.asked;
        self.moved.notify_all();
        loop {
            if let Some((at, e)) = &n.failed
                && *at >= want
            {
                return Err(format!("sync: {e}"));
            }
            if n.files >= want {
                return Ok(());
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || stop.load(Ordering::Relaxed) {
                return Err(format!(
                    "sync_now: the pass hadn't finished within {} s (it goes on)",
                    most.as_secs()
                ));
            }
            n = self
                .moved
                .wait_timeout(n, left)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }
}
