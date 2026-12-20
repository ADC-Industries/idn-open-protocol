//! What the sync keeps: links, gone marks, pins and the state file.

use super::*;

/// Which way a synced set goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Changes sent and taken.
    #[default]
    Both,
    /// Only sent (this campus is where the set is made).
    Publish,
    /// Only taken.
    Take,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Both => "both",
            Mode::Publish => "publish",
            Mode::Take => "take",
        }
    }

    pub fn of(s: &str) -> Option<Mode> {
        Some(match s {
            "both" => Mode::Both,
            "publish" => Mode::Publish,
            "take" => Mode::Take,
            _ => return None,
        })
    }

    pub(super) fn sends(self) -> bool {
        self != Mode::Take
    }

    pub(super) fn takes(self) -> bool {
        self != Mode::Publish
    }
}

/// An item's file to fetch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Fetch {
    pub(super) sha256: String,
    /// Why the last try failed ("" none yet).
    pub(super) why: String,
}

/// One synced set, as this campus knows it.
#[derive(Debug, Clone, Default)]
pub(super) struct Link {
    pub(super) mode: Mode,
    /// This campus's next batch's number.
    pub(super) next: u64,
    /// Per other campus, the last batch taken.
    pub(super) read: BTreeMap<String, u64>,
    /// Per item, its state last agreed (hashed, [`item_json`]).
    pub(super) base: BTreeMap<String, String>,
    /// Per set, its state last agreed ([`set_json`]).
    pub(super) sets: BTreeMap<String, Value>,
    /// Per set, its last few states (sent or taken): what two campuses' changes made at
    /// once started from, to merge them.
    pub(super) hist: BTreeMap<String, VecDeque<Value>>,
    /// Items another campus changed while this one did too: theirs, waiting for a choice
    /// (`{"from", "now", "name"}`).
    pub(super) choices: BTreeMap<String, Value>,
    /// Items whose choice was made here and sent, until another campus's change of them
    /// comes: the hashes of the version kept and of the other (`{"kept", "other"}`). Two
    /// campuses choosing differently at once is seen by it.
    pub(super) chose: BTreeMap<String, Value>,
    /// Per other campus, what it says of itself (`{"name", "set", "marks"}`).
    pub(super) far: BTreeMap<String, Value>,
    /// The hash of what this campus last said of itself.
    pub(super) told: String,
    /// The files known to be in the place, by SHA-256.
    pub(super) files: BTreeSet<String>,
    /// Items whose bytes are on their way in.
    pub(super) fetch: BTreeMap<String, Fetch>,
    /// Of those, the files (SHA-256s) the place hasn't got: asked for in this campus's
    /// `about`, so the campus that has one sends it (one over its size limit too).
    pub(super) missing: BTreeSet<String>,
    /// Deletes stay local: one made at another campus deletes nothing here, one made
    /// here nothing anywhere else.
    pub(super) local: bool,
    /// What this campus deleted while deletes stay local (an item, a set under the top,
    /// an entry): `{"what", "name", "at", "set"?}`. The other campuses keep theirs; a
    /// change of theirs to it is passed over here until it is taken again.
    pub(super) left: BTreeMap<String, Value>,
    /// What another campus deleted and this one kept (deletes local here, travelling
    /// there): this campus's own from then on, no longer sent or taken (`{"what"}`).
    pub(super) own: BTreeMap<String, Value>,
    /// Per item, set or entry, the campuses that no longer have it: since when, by whom,
    /// and why it is kept here ([`Gone`]).
    pub(super) gone: BTreeMap<String, BTreeMap<String, Gone>>,
    /// The last change another campus made to what isn't taken here now (something left,
    /// or in a set left out): `{"from", "r"}`, taken in when it is taken again.
    pub(super) parked: BTreeMap<String, Value>,
    /// Sets under the top left out here: nothing of them, nor of the sets under them, is
    /// sent or taken.
    pub(super) out: BTreeSet<String>,
    /// Notes still to send (`back`: a thing taken again).
    pub(super) notes: Vec<Value>,
    /// What was deleted here for every campus (asked so with that delete): sent as a
    /// delete that travels, whatever `local` says, then forgotten.
    pub(super) ev: BTreeSet<String>,
    /// Who deleted what here and when (`{"by", "at"}` by id; only what this link agreed):
    /// said with the delete, then forgotten.
    pub(super) del: BTreeMap<String, Value>,
    /// What sync deleted here, another campus's delete taken in (`{"id", "what", "name",
    /// "at", "by", "campus", "everywhere"}`), the newest last: at most [`DELETED_KEPT`].
    pub(super) deleted: VecDeque<Value>,
    /// A delete another campus made for every campus is refused here (the thing kept
    /// as this campus's own); not so: it is deleted here too, into this campus's trash.
    pub(super) refuse: bool,
    /// Sets of which a change came as what changed only ([`changes`]) and the state it
    /// was made from isn't known here (its hash): asked for whole in this campus's
    /// `about`.
    pub(super) need: BTreeMap<String, String>,
    /// The asks for a whole set answered (campus, set and hash, as one string): not
    /// kept through a restart, when one is answered once more.
    pub(super) answered: BTreeSet<String>,
    /// Goes up whenever anything of this link changes that says how a set is seen by
    /// the other campuses (what is agreed, left, kept apart, taken in).
    pub(super) turn: u64,
    /// Large sets found as agreed, each as it was then and the `turn` it was found in:
    /// one that is still the same in the same turn has nothing to send, and is not
    /// looked through again ([`SAME_FROM`]). Not kept through a restart.
    pub(super) same: std::cell::RefCell<BTreeMap<String, (u64, Set)>>,
    /// Per other campus, when something new of it was last read here (changes, its batch
    /// number moved, what it says of itself changed; Unix ms, this campus's clock).
    pub(super) news: BTreeMap<String, u64>,
    /// Per other campus, what its `seen` said (Unix ms, that campus's clock; `None`: no
    /// such file) and when it was read here (Unix ms): read at most every
    /// [`SEEN_EVERY`]. Not kept through a restart.
    pub(super) seen: BTreeMap<String, (Option<u64>, u64)>,
    /// When this campus last wrote its own `seen` (Unix ms). Not kept through a restart.
    pub(super) seen_put: u64,
    /// When this campus last finished a pass of the set without an error (Unix ms). Not
    /// kept through a restart.
    pub(super) last_pass: Option<u64>,
    /// How many passes of the set finished without an error. Not kept through a restart.
    pub(super) passes: u64,
    /// The library's change number ([`Index::seq`]) when the last such pass worked out
    /// what to send: a change after it is not sent yet. `None`: no pass since the library
    /// started or the link changed. Not kept through a restart.
    pub(super) sent_seq: Option<u64>,
}

impl Link {
    /// Whether nothing is kept from the other campuses here or held back from them (the
    /// plain case: no views to make).
    pub(super) fn plain(&self) -> bool {
        self.left.is_empty() && self.own.is_empty() && self.out.is_empty()
    }

    /// Whether media item `item` was taken out of set `set` at this campus only (the
    /// other campuses keep it in theirs).
    pub(super) fn took_out(&self, set: &str, item: &str) -> bool {
        self.left.contains_key(&out_key(set, item))
    }

    /// The media items taken out of set `set` at this campus only.
    pub(super) fn taken_out(&self, set: &str) -> Vec<String> {
        self.left
            .values()
            .filter(|k| k["what"] == "set_item" && k["set"] == set)
            .filter_map(|k| k["item"].as_str().map(str::to_owned))
            .collect()
    }

    /// The campuses that no longer have `id`: `[{"campus", "name", "at", "by",
    /// "everywhere", "kept"}]` ([`Gone::to_answer`]).
    pub(super) fn gone_at(&self, id: &str) -> Option<Value> {
        let g = self.gone.get(id).filter(|g| !g.is_empty())?;
        Some(Value::Array(
            g.iter()
                .map(|(c, g)| {
                    let name = self.far.get(c).map_or(Value::Null, |a| a["name"].clone());
                    let mut v = g.to_answer();
                    v["campus"] = json!(c);
                    v["name"] = name;
                    v
                })
                .collect(),
        ))
    }

    /// Campus `from` no longer has `id`, kept here as `g` says.
    pub(super) fn mark_gone(&mut self, id: &str, from: &str, g: Gone) {
        self.gone
            .entry(id.to_owned())
            .or_default()
            .insert(from.to_owned(), g);
    }

    /// What sync deleted here (`d`: [`Link::deleted`]'s form), the oldest let go of past
    /// [`DELETED_KEPT`].
    pub(super) fn note_deleted(&mut self, d: Value) {
        self.deleted.push_back(d);
        while self.deleted.len() > DELETED_KEPT {
            self.deleted.pop_front();
        }
    }

    /// Whether this link agreed `id` with the other campuses (an item, a set, or an entry
    /// or folder of one, or a media item in one as [`out_key`] names it): a delete of it
    /// is said to them.
    pub(super) fn agreed(&self, id: &str) -> bool {
        if let Some((set, item)) = id.split_once('/') {
            return self.sets.get(set).is_some_and(|a| {
                a["items"]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|x| x == item))
            });
        }
        self.base.contains_key(id)
            || self.sets.contains_key(id)
            || self
                .sets
                .values()
                .any(|s| s["entries"].get(id).is_some() || s["folders"].get(id).is_some())
    }

    /// Who deleted `id` here and when, as said with the delete (`{"by", "at"}`): as
    /// recorded at the delete, else an item's as the trash has it; the time `at` when
    /// not known.
    pub(super) fn who_deleted(&self, ix: &Index, id: &str, at: u64) -> (Value, u64) {
        if let Some(d) = self.del.get(id) {
            return (d["by"].clone(), d["at"].as_u64().unwrap_or(at));
        }
        match ix.trash.get(id) {
            Some(t) => (json!(t.by), t.at.saturating_mul(1000)),
            None => (Value::Null, at),
        }
    }

    /// Whether the bytes `sha` of item `id`, not here, can no longer come: not in the
    /// place, and every other campus has let the item go.
    pub(super) fn unavailable(&self, id: &str, sha: &str) -> bool {
        let Some(g) = self.gone.get(id) else {
            return false;
        };
        !self.files.contains(sha)
            && !self.far.is_empty()
            && self.far.keys().all(|c| g.contains_key(c))
    }
}

/// What sync keeps of what it deleted here, per synced set, at most
/// ([`SetSync::deleted_here`]).
pub const DELETED_KEPT: usize = 500;

/// Why a thing another campus no longer has is kept here ([`Gone::kept`]).
pub(super) mod kept {
    /// That campus let it go: its deletes stay local, so its delete never came here.
    pub const LET_GO: &str = "let_go";
    /// Deletes stay local here: the delete that came was not taken.
    pub const LOCAL: &str = "local";
    /// A delete made for every campus, refused here.
    pub const REFUSED: &str = "refused";
    /// Changed here since it was last agreed.
    pub const CHANGED_HERE: &str = "changed_here";
    /// Held in use here (an item, or an entry whose item is).
    pub const USED_HERE: &str = "used_here";
    /// Deleted here too, then put back from the trash here: back here only.
    pub const PUT_BACK: &str = "put_back";
}

/// Another campus no longer having a thing this campus still has ([`Link::gone`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Gone {
    /// Since when (Unix ms): the delete's own time when that campus said it, else when it
    /// came here.
    pub(super) at: u64,
    /// Who deleted it there, when said (as the trash's `by`: `MACHINE (user)`).
    pub(super) by: Option<String>,
    /// It was deleted there for every campus.
    pub(super) everywhere: bool,
    /// Why it is kept here ([`kept`]; "" not known: kept before this was said).
    pub(super) kept: String,
}

impl Gone {
    /// One from record `r` that campus sent (its `by`, its `at` else now), kept here for
    /// reason `kept`.
    pub(super) fn of(r: &Value, kept: &str) -> Gone {
        Gone {
            at: r["at"].as_u64().filter(|a| *a > 0).unwrap_or_else(now_ms),
            by: r["by"].as_str().map(str::to_owned),
            everywhere: r["ev"] == true,
            kept: kept.to_owned(),
        }
    }

    /// As kept in the state: `{"at", "by"?, "ev"?, "kept"?}`.
    pub(super) fn to_json(&self) -> Value {
        let mut v = json!({ "at": self.at });
        if let Some(b) = &self.by {
            v["by"] = json!(b);
        }
        if self.everywhere {
            v["ev"] = json!(true);
        }
        if !self.kept.is_empty() {
            v["kept"] = json!(self.kept);
        }
        v
    }

    /// As kept (a plain number: only its time, as kept before the rest was).
    pub(super) fn from_json(v: &Value) -> Option<Gone> {
        if let Some(at) = v.as_u64() {
            return Some(Gone {
                at,
                ..Gone::default()
            });
        }
        Some(Gone {
            at: v["at"].as_u64()?,
            by: v["by"].as_str().map(str::to_owned),
            everywhere: v["ev"] == true,
            kept: v["kept"].as_str().unwrap_or("").to_owned(),
        })
    }

    /// As answered: `{"at", "by", "everywhere", "kept"}` (`by`, `kept` null when not
    /// known).
    pub(super) fn to_answer(&self) -> Value {
        json!({"at": self.at, "by": self.by, "everywhere": self.everywhere,
            "kept": (!self.kept.is_empty()).then_some(&self.kept)})
    }
}

/// Now, in Unix ms.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// One holder's pins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Pins {
    pub(super) ids: BTreeSet<String>,
    pub(super) sets: BTreeSet<String>,
    /// Per set, kinds of entry: the content of every entry of those kinds in that set and
    /// the sets under it, without the sets' media items.
    pub(super) kinds: BTreeMap<String, BTreeSet<String>>,
}

impl Pins {
    /// How many pins: items, sets, and each kind pinned in a set.
    pub(super) fn count(&self) -> usize {
        self.ids.len() + self.sets.len() + self.kinds.values().map(BTreeSet::len).sum::<usize>()
    }
}

/// At most this many pins (items, sets and kinds in a set) a holder…
pub const MAX_PINS: usize = 10_000;
/// …and this many holders pinning.
pub const MAX_PIN_HOLDERS: usize = 64;

/// The sync's settings and state, kept in [`STATE_FILE`].
#[derive(Debug, Clone, Default)]
pub(super) struct State {
    /// This campus's id in the place (made once).
    pub(super) campus: String,
    /// Its name, as other campuses show it.
    pub(super) name: String,
    /// Index changes all day (default), or only inside the place's hours.
    pub(super) index_in_hours: bool,
    /// A plain folder as the place (a share on site), when no other is given; "" none.
    pub(super) folder: String,
    /// On-demand: an item another campus shares comes as an entry only; its file is
    /// fetched when pinned or asked for ([`SetSync::pins`], [`SetSync::fetch`]). Off: every
    /// file comes (a full copy).
    pub(super) on_demand: bool,
    /// Per holder, the items and sets it pins (kept here and fetched ahead).
    pub(super) pins: BTreeMap<String, Pins>,
    /// Items asked for ([`SetSync::fetch`]) until they have come.
    pub(super) wanted: BTreeSet<String>,
    pub(super) links: BTreeMap<String, Link>,
}

/// A set holding at least this many entries and items has its earlier states kept in
/// the state file as what differs from the agreed one ([`hist_kept`]).
pub(super) const HIST_BY_CHANGE_FROM: usize = 200;

/// The key of an earlier state kept as what differs from the agreed one (`true`: the
/// agreed one itself). Never a field of a set's state.
pub(super) const HIST_AS_CHANGE: &str = "~from_agreed";

/// A link's earlier set states as the state file keeps them: those of a large set not
/// whole, each as what differs from the set's agreed state, so the file holds the set
/// once. [`hist_read`] makes each whole again.
pub(super) fn hist_kept(l: &Link) -> Value {
    let kept: Map<String, Value> = l
        .hist
        .iter()
        .map(|(id, h)| {
            let agreed = l.sets.get(id);
            let states: Vec<Value> = h
                .iter()
                .map(|v| {
                    let n = v["entries"].as_object().map_or(0, Map::len)
                        + v["items"].as_array().map_or(0, Vec::len);
                    match agreed {
                        Some(a) if a == v => json!({HIST_AS_CHANGE: true}),
                        Some(a) if n >= HIST_BY_CHANGE_FROM => {
                            json!({HIST_AS_CHANGE: changes(a, v)})
                        }
                        _ => v.clone(),
                    }
                })
                .collect();
            (id.clone(), Value::Array(states))
        })
        .collect();
    Value::Object(kept)
}

/// An earlier set state read from the state file, `agreed` being the set's agreed state
/// there ([`hist_kept`]).
pub(super) fn hist_read(agreed: &Value, v: Value) -> Value {
    match v.get(HIST_AS_CHANGE) {
        Some(Value::Bool(true)) => agreed.clone(),
        Some(d) => changed(agreed, d),
        None => v,
    }
}

/// [`Link::gone`] as kept in the state: per id, per campus, [`Gone::to_json`].
pub(super) fn gone_json(l: &Link) -> Value {
    let m: Map<String, Value> = l
        .gone
        .iter()
        .map(|(id, g)| {
            let g: Map<String, Value> = g.iter().map(|(c, x)| (c.clone(), x.to_json())).collect();
            (id.clone(), Value::Object(g))
        })
        .collect();
    Value::Object(m)
}

/// What stays here that other campuses no longer have, with those campuses.
pub(super) fn far_gone(st: &State) -> BTreeMap<String, Value> {
    st.links
        .values()
        .flat_map(|l| {
            l.gone
                .keys()
                .filter_map(|id| Some((id.clone(), l.gone_at(id)?)))
        })
        .collect()
}

/// The campuses this one syncs with, and itself, by id: their names (`null` until said).
pub(super) fn campus_names(st: &State) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = st
        .links
        .values()
        .flat_map(|l| l.far.iter().map(|(c, a)| (c.clone(), a["name"].clone())))
        .collect();
    out.insert(st.campus.clone(), json!(st.name));
    out
}

/// Holders' marks at the other campuses, as `HOLDER@CAMPUS` → ids.
pub(super) fn far_marks(st: &State) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for l in st.links.values() {
        for (c, a) in &l.far {
            let campus = a["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(c);
            for (h, ids) in a["marks"].as_object().into_iter().flatten() {
                out.entry(format!("{h}@{campus}")).or_default().extend(
                    ids.as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|i| i.as_str().map(str::to_owned)),
                );
            }
        }
    }
    out
}

impl State {
    pub(super) fn to_json(&self) -> Value {
        let links: Map<String, Value> = self
            .links
            .iter()
            .map(|(t, l)| {
                let fetch: Map<String, Value> = l
                    .fetch
                    .iter()
                    .map(|(id, f)| (id.clone(), json!({"sha256": f.sha256, "why": f.why})))
                    .collect();
                (
                    t.clone(),
                    json!({"mode": l.mode.name(), "next": l.next, "read": l.read,
                        "base": l.base, "sets": l.sets, "hist": hist_kept(l), "choices": l.choices,
                        "chose": l.chose,
                        "far": l.far,
                        "told": l.told, "files": l.files, "fetch": fetch, "missing": l.missing,
                        "local": l.local, "left": l.left, "own": l.own, "gone": gone_json(l),
                        "parked": l.parked, "out": l.out, "notes": l.notes, "ev": l.ev,
                        "del": l.del, "deleted": l.deleted,
                        "refuse": l.refuse, "need": l.need, "news": l.news}),
                )
            })
            .collect();
        json!({"campus": self.campus, "name": self.name, "index_in_hours": self.index_in_hours,
            "folder": self.folder, "on_demand": self.on_demand,
            "pins": self.pins.iter()
                .map(|(h, p)| (h.clone(), json!({"ids": p.ids, "sets": p.sets, "kinds": p.kinds})))
                .collect::<Map<String, Value>>(),
            "wanted": self.wanted, "links": links})
    }

    pub(super) fn from_json(v: &Value) -> State {
        let map = |v: &Value| -> Map<String, Value> { v.as_object().cloned().unwrap_or_default() };
        let links = map(&v["links"])
            .into_iter()
            .map(|(t, l)| {
                let link = Link {
                    mode: l["mode"].as_str().and_then(Mode::of).unwrap_or_default(),
                    next: l["next"].as_u64().unwrap_or(0),
                    read: map(&l["read"])
                        .into_iter()
                        .filter_map(|(c, n)| Some((c, n.as_u64()?)))
                        .collect(),
                    base: map(&l["base"])
                        .into_iter()
                        .filter_map(|(i, h)| Some((i, h.as_str()?.to_owned())))
                        .collect(),
                    sets: map(&l["sets"]).into_iter().collect(),
                    hist: map(&l["hist"])
                        .into_iter()
                        .map(|(i, h)| {
                            let agreed = &l["sets"][&i];
                            let h = h.as_array().cloned().unwrap_or_default();
                            (i, h.into_iter().map(|v| hist_read(agreed, v)).collect())
                        })
                        .collect(),
                    choices: map(&l["choices"]).into_iter().collect(),
                    // (A state written before this was kept: none.)
                    chose: map(&l["chose"]).into_iter().collect(),
                    far: map(&l["far"]).into_iter().collect(),
                    told: l["told"].as_str().unwrap_or("").to_owned(),
                    files: l["files"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s.as_str().map(str::to_owned))
                        .collect(),
                    fetch: map(&l["fetch"])
                        .into_iter()
                        .map(|(id, f)| {
                            (
                                id,
                                Fetch {
                                    sha256: f["sha256"].as_str().unwrap_or("").to_owned(),
                                    why: f["why"].as_str().unwrap_or("").to_owned(),
                                },
                            )
                        })
                        .collect(),
                    missing: l["missing"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s.as_str().map(str::to_owned))
                        .collect(),
                    // (A set synced before deletes could stay local: they travel.)
                    local: l["local"] == true,
                    left: map(&l["left"]).into_iter().collect(),
                    own: map(&l["own"]).into_iter().collect(),
                    gone: map(&l["gone"])
                        .into_iter()
                        .map(|(i, g)| {
                            // (Each a plain time as kept before who and why were, or
                            // [`Gone`] as kept now.)
                            let g = map(&g)
                                .into_iter()
                                .filter_map(|(c, g)| Some((c, Gone::from_json(&g)?)))
                                .collect();
                            (i, g)
                        })
                        .collect(),
                    parked: map(&l["parked"]).into_iter().collect(),
                    out: l["out"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s.as_str().map(str::to_owned))
                        .collect(),
                    notes: l["notes"].as_array().cloned().unwrap_or_default(),
                    ev: strs(&l["ev"]).into_iter().collect(),
                    // (A state written before these were kept: none.)
                    del: map(&l["del"]).into_iter().collect(),
                    deleted: l["deleted"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|d| d.is_object())
                        .cloned()
                        .collect(),
                    refuse: l["refuse"] == true,
                    need: map(&l["need"])
                        .into_iter()
                        .filter_map(|(i, h)| Some((i, h.as_str()?.to_owned())))
                        .collect(),
                    answered: BTreeSet::new(),
                    turn: 0,
                    same: Default::default(),
                    // (A state written before this was kept: none yet.)
                    news: map(&l["news"])
                        .into_iter()
                        .filter_map(|(c, at)| Some((c, at.as_u64()?)))
                        .collect(),
                    seen: BTreeMap::new(),
                    seen_put: 0,
                    last_pass: None,
                    passes: 0,
                    sent_seq: None,
                };
                (t, link)
            })
            .collect();
        State {
            campus: v["campus"].as_str().unwrap_or("").to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            index_in_hours: v["index_in_hours"] == true,
            folder: v["folder"].as_str().unwrap_or("").to_owned(),
            on_demand: v["on_demand"] == true,
            pins: map(&v["pins"])
                .into_iter()
                .map(|(h, p)| {
                    let set = |k: &str| -> BTreeSet<String> {
                        p[k].as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|x| x.as_str().map(str::to_owned))
                            .collect()
                    };
                    (
                        h,
                        Pins {
                            ids: set("ids"),
                            sets: set("sets"),
                            // (A state written before kinds were pinned: none.)
                            kinds: map(&p["kinds"])
                                .into_iter()
                                .map(|(s, k)| (s, strs(&k).into_iter().collect::<BTreeSet<_>>()))
                                .filter(|(_, k)| !k.is_empty())
                                .collect(),
                        },
                    )
                })
                .collect(),
            wanted: v["wanted"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
            links,
        }
    }
}
