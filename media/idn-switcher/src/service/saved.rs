//! What the switcher keeps in its state directory between runs: scenes, mixes, inputs
//! (`sources.json`), screens, the monitor, timers; restored at start, saved shots made
//! once their camera appears.
//!
//! Every input has a `uid` here, made when it is added and kept for good: the files name
//! inputs by it, never by their label (two inputs may have the same one).

use super::media::{NOT_WAITED_FOR, Ready};
use super::setups::Missing;
use super::*;
use idn_common::backoff::Backoff;

/// A new input's uid.
pub(super) fn new_uid() -> String {
    idn_open_protocol::random::token_hex(8)
}

/// The uid a saved input or scene has in its file.
pub(super) fn uid_in(x: &Value) -> Option<&str> {
    x["uid"].as_str().filter(|u| !u.is_empty())
}

/// A saved input without its uid: what it is made from.
pub(super) fn made_from(x: &Value) -> Value {
    let mut x = x.clone();
    if let Some(o) = x.as_object_mut() {
        o.remove("uid");
    }
    x
}

/// The first wait and the longest between two tries of a sound card that couldn't be opened
/// (as one lost while it plays).
const CARD_WAITS: (Duration, Duration) = (Duration::from_secs(3), Duration::from_secs(60));

/// How often what keeps trying looks whether it still should.
const STILL_WANTED: Duration = Duration::from_millis(500);

/// The monitor's saved sound card that couldn't be opened ([`Service::restore_monitor`]).
#[derive(Debug, Clone)]
pub(super) struct CardWanted {
    /// As saved (`""`: the default one).
    pub(super) card: String,
    pub(super) error: String,
}

/// A saved layer of a scene whose input isn't here: kept for the next save, and put in the
/// scene once that input is.
#[derive(Debug, Clone)]
pub(super) struct Unplaced {
    /// The id of the layer it was just over (`None`: the lowest).
    pub(super) below: Option<u64>,
    /// The layer as saved, its input by uid.
    pub(super) item: Value,
}

/// Puts `unplaced` back among a scene's `items` (the lowest first): each over the layer it
/// was over, or as the lowest when that one is gone.
pub(super) fn put_back(items: &mut Vec<Value>, unplaced: &[Unplaced]) {
    for u in unplaced {
        let under = items
            .iter()
            .position(|i| u.below.is_some() && i["id"].as_u64() == u.below);
        items.insert(under.map_or(0, |k| k + 1), u.item.clone());
    }
}

/// The saved input `x`, still to be made, under the uid and label its place has now.
fn as_now(mut x: Value, uid: &str, label: &str) -> Value {
    if let Some(o) = x.as_object_mut() {
        o.insert("uid".into(), json!(uid));
        o.insert("label".into(), json!(label));
    }
    x
}

/// Whether the saved input `x` is among `made` (as [`Service::saved_input`] keeps them): the
/// same one by uid; where one of the two has no uid, one just like it under the same label.
/// (Two of the same file and label are two inputs: the second was taken for the first.)
pub(super) fn is_made(x: &Value, made: &[Value]) -> bool {
    made.iter().any(|k| match (uid_in(x), uid_in(k)) {
        (Some(x), Some(k)) => x == k,
        _ => made_from(k) == made_from(x),
    })
}

/// `p` with what `v`, as [`Service::save_mixing`] wrote it, says; a part of it that can't be
/// stays as it is.
pub(super) fn mixing_saved(v: &Value, p: crate::mixing::MixingPrefs) -> crate::mixing::MixingPrefs {
    let part = |k: &str| v[k].as_f64().map(|x| x as f32);
    let mut p = p
        .with_shoulder(part("knee"), part("peak_nits"))
        .unwrap_or(p);
    if let Some(s) = v["setting"].as_str()
        && let Ok(s) = crate::mixing::MixingSetting::parse(s)
    {
        p.setting = s;
    }
    p
}

impl Service {
    /// Keeps the scenes in the state directory (`scenes.json`), each item's input named by
    /// its uid so they come back after a restart (§S.12).
    pub(super) fn save_scenes(&self) {
        let saving = self.store.saving();
        // (Read by type, each layer written as the state writes it:.)
        let inputs = self.sw.input_names();
        let uid = |id: u64| {
            inputs
                .iter()
                .find(|i| u64::from(i.id) == id)
                .map(|i| i.uid.clone())
        };
        let scenes: Vec<Value> = inputs
            .iter()
            .filter(|i| i.scene)
            .map(|i| {
                let mut items: Vec<Value> = self
                    .sw
                    .scene(i.id)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|it| {
                        let mut it = serde_json::to_value(state_schema::Layer::from(it)).ok()?;
                        if let Some(src) = it["source"].as_u64() {
                            it["source"] = json!({"input": uid(src)?});
                        }
                        Some(it)
                    })
                    .collect();
                // Items saved for an input that wasn't here at the start.
                if let Some(waiting) = self.unplaced_items.lock_ok().get(&i.uid) {
                    put_back(&mut items, waiting);
                }
                json!({"uid": i.uid, "label": i.label, "items": items})
            })
            .collect();
        saving.keep(SCENES_FILE, &Value::Array(scenes));
    }

    /// Keeps the global layers' definitions in the state directory (`global-layers.json`,
    /// §S.5), each one's input by its uid (one that wasn't here at the start as it was
    /// saved, until the layer is set again).
    pub(super) fn save_globals(&self) {
        let saving = self.store.saving();
        let uid = |id: u64| u32::try_from(id).ok().and_then(|id| self.sw.uid_of(id));
        let unplaced = self.unplaced_globals.lock_ok().clone();
        // (Read by type, each written as the state writes it:.)
        let list: Vec<Value> = self
            .sw
            .global_layers()
            .iter()
            .filter_map(|g| serde_json::to_value(state_schema::Layer::from(g)).ok())
            .filter_map(|mut g| {
                if let Some(saved) = g["id"].as_u64().and_then(|id| unplaced.get(&id)) {
                    return Some(saved.clone());
                }
                if let Some(src) = g["source"].as_u64() {
                    g["source"] = json!({"input": uid(src)?});
                }
                Some(g)
            })
            .collect();
        saving.keep(GLOBALS_FILE, &Value::Array(list));
    }

    /// Brings the `saved` global layers back (before the scenes, whose copies name them),
    /// their inputs by uid, under their ids; the ones there are now go first. One whose
    /// input isn't here shows nothing (kept as saved for the next save). What isn't as saved
    /// is said in the log and in `not_here`.
    pub(super) fn restore_globals(&self, saved: Vec<Value>, not_here: &mut Missing) {
        for g in self.sw.global_layers() {
            let _ = self.sw.remove_global_layer(g.id);
        }
        self.unplaced_globals.lock_ok().clear();
        self.add_globals(saved, not_here);
    }

    /// [`restore_globals`](Self::restore_globals), those there are now staying.
    pub(super) fn add_globals(&self, saved: Vec<Value>, not_here: &mut Missing) {
        for g in saved {
            let name = g["name"].as_str().unwrap_or("").to_owned();
            let mut v = g.clone();
            let mut missing = false;
            if let Some(l) = g["source"]["input"].as_str() {
                match self.sw.input_by_uid(l) {
                    Some(id) => v["source"] = json!(id),
                    None => {
                        // Shows nothing until set again.
                        v["source"] = json!({"colour": "#000000"});
                        v["opacity"] = json!(0.0);
                        missing = true;
                    }
                }
            }
            match crate::scene::Item::from_json(&v)
                .and_then(|def| self.sw.set_global_layer(def, false))
            {
                Ok(id) => {
                    if missing {
                        idn_open_protocol::log::log(&format!(
                            "switcher: global layer {id} ({name}): its input isn't here; it shows nothing"
                        ));
                        not_here.waits("global_layer", &name, "its input isn't here");
                        self.unplaced_globals.lock_ok().insert(u64::from(id), g);
                    }
                }
                Err(e) => {
                    idn_open_protocol::log::log(&format!("switcher: a saved global layer: {e}"));
                    not_here.gone("global_layer", &name, &e);
                }
            }
        }
    }

    /// Keeps the multiview's layout and whether it is sent (`multiview.json`, §S.7): its
    /// tiles' inputs and scenes by uid, mixes by name (`null`: the default layout).
    pub(super) fn save_multiview(&self) {
        let saving = self.store.saving();
        let st = self.sw.state_to_keep();
        let mv = &st["multiview"];
        let tiles = if mv["custom"] == true {
            let uid = |id: &Value| {
                st["inputs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|i| i["id"] == *id)
                    .map_or(Value::Null, |i| i["uid"].clone())
            };
            let mix = |id: &Value| {
                st["mixes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|m| m["id"] == *id)
                    .map_or(Value::Null, |m| m["name"].clone())
            };
            Value::Array(
                mv["tiles"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|t| {
                        let mut t = t.clone();
                        t["id"] = match t["kind"].as_str() {
                            Some("input" | "scene") => uid(&t["id"]),
                            Some("mix") => mix(&t["id"]),
                            _ => Value::Null,
                        };
                        t
                    })
                    .collect(),
            )
        } else {
            Value::Null
        };
        saving.keep(
            MULTIVIEW_FILE,
            &json!({"output": mv["output"], "tiles": tiles}),
        );
    }

    /// Brings the multiview back as `saved` (after the mixes): its layout (tiles whose
    /// input, scene or mix isn't here left out, said in `not_here`) and, if kept, whether it
    /// is sent (`at_start`: only turned on, so a program started with its multiview sent
    /// keeps it).
    pub(super) fn restore_multiview(&self, saved: &Value, at_start: bool, not_here: &mut Missing) {
        let mixes = self.sw.mix_names();
        let tiles = match &saved["tiles"] {
            Value::Array(list) => {
                let mut out = Vec::new();
                for t in list {
                    let mut t = t.clone();
                    let name = t["id"].as_str();
                    let id = match t["kind"].as_str() {
                        Some("input" | "scene") => {
                            name.and_then(|u| self.sw.input_by_uid(u)).map(Value::from)
                        }
                        Some("mix") => name
                            .and_then(|n| mixes.iter().find(|(_, m)| m == n))
                            .map(|(id, _)| Value::from(*id)),
                        _ => Some(Value::Null),
                    };
                    match id {
                        Some(id) => {
                            t["id"] = id;
                            match crate::multiview::TileSpec::from_json(&t) {
                                Ok(tile) => out.push(tile),
                                Err(e) => {
                                    idn_open_protocol::log::log(&format!(
                                        "switcher: a saved multiview tile: {e}"
                                    ));
                                    not_here.gone("multiview", "", &format!("a tile: {e}"));
                                }
                            }
                        }
                        None => {
                            let why = format!(
                                "the tile {} left out: its {} isn't here",
                                t["rect"],
                                t["kind"].as_str().unwrap_or("input")
                            );
                            idn_open_protocol::log::log(&format!("switcher: the multiview: {why}"));
                            not_here.gone("multiview", "", &why);
                        }
                    }
                }
                Some(out)
            }
            _ => None,
        };
        if let Err(e) = self.sw.set_multiview_layout(tiles) {
            idn_open_protocol::log::log(&format!("switcher: the saved multiview: {e}"));
            not_here.gone("multiview", "", &e);
        }
        if let Some(on) = saved["output"].as_bool().filter(|on| *on || !at_start)
            && let Err(e) = self.sw.multiview_output(on)
        {
            idn_open_protocol::log::log(&format!("switcher: the multiview's output: {e}"));
            not_here.gone("multiview", "", &format!("its output: {e}"));
        }
    }

    /// Keeps the mixes' names and formats in the state directory (`mixes.json`).
    pub(super) fn save_mixes(&self) {
        let saving = self.store.saving();
        let mixes = self.mixes_to_keep();
        saving.keep(MIXES_FILE, &mixes);
    }

    /// The mixes as `mixes.json` keeps them: those here, then those that couldn't be made
    /// ([`Service::unmade_mixes`]) but whose name another has now.
    fn mixes_to_keep(&self) -> Value {
        let mut mixes = saved_mixes(&self.sw.state_to_keep());
        if let Value::Array(list) = &mut mixes {
            for m in self.unmade_mixes.lock_ok().iter() {
                if !list.iter().any(|x| x["name"] == m["name"]) {
                    list.push(m.clone());
                }
            }
        }
        mixes
    }

    /// The files whose last save failed (a full disk) written again, as things are now.
    /// (A setup's settings by input and `program.json` are tried again by their own
    /// threads.)
    pub(super) fn save_unsaved(&self) {
        for name in self.store.to_save_again() {
            self.save_file(&name);
        }
    }

    /// Writes the file `name` as things are now, if it is one of those saved here.
    pub(super) fn save_file(&self, name: &str) {
        match name {
            SOURCES_FILE => self.save_sources(),
            GLOBALS_FILE => self.save_globals(),
            SCENES_FILE => self.save_scenes(),
            MIXES_FILE => self.save_mixes(),
            MULTIVIEW_FILE => self.save_multiview(),
            SCREENS_FILE => self.save_screens(),
            MONITOR_FILE => self.save_monitor(),
            CHROMA_FILE => self.save_chroma(),
            MIXING_FILE => self.save_mixing(),
            CLOCK_FILE => self.save_clock(),
            DELAY_MEMORY_FILE => self.save_delay_memory(),
            NETWORK_FILE => self.save_network(),
            RECORDINGS_FILE => self.save_recordings(),
            TIMERS_FILE => self.save_timers(),
            SHOW_FILE => {
                // (The show held first, then the store: as everywhere.)
                let r = self.show.lock_ok();
                self.store.keep(SHOW_FILE, &r.show.to_json());
            }
            _ => {}
        }
    }

    /// A saved mix `m` that couldn't be made: kept for the next start unless it is the mix's
    /// own fault (its size, its name). (It was gone from the file at the next save.)
    fn mix_not_made(&self, m: &Value, e: &std::io::Error, not_here: &mut Missing) {
        let own = e.kind() == std::io::ErrorKind::InvalidInput;
        idn_open_protocol::log::log(&format!("switcher: a saved mix: {e}"));
        not_here.gone("mix", m["name"].as_str().unwrap_or(""), &e.to_string());
        if !own {
            self.unmade_mixes.lock_ok().push(m.clone());
        }
    }

    /// Brings the `saved` mixes back, their buses' inputs found by uid, and their transition
    /// (a luma wipe's pattern by uid too: one whose pattern isn't here comes back as a mix).
    /// What isn't as saved is said in `not_here`.
    pub(super) fn restore_mixes(&self, saved: Vec<Value>, not_here: &mut Missing) {
        self.unmade_mixes.lock_ok().clear();
        self.add_mixes(saved, not_here);
    }

    /// Makes the `saved` mixes beside those here ([`restore_mixes`](Self::restore_mixes)).
    pub(super) fn add_mixes(&self, saved: Vec<Value>, not_here: &mut Missing) {
        for m in saved {
            let (w, h) = (
                m["width"].as_u64().unwrap_or(0),
                m["height"].as_u64().unwrap_or(0),
            );
            let name = m["name"].as_str().unwrap_or("");
            let made = if m["follow"].as_bool().unwrap_or(false) {
                self.sw.add_following_mix(name, w as usize, h as usize)
            } else {
                self.sw.add_mix(name, w as usize, h as usize)
            };
            if m["follow"].as_bool().unwrap_or(false) {
                // (Its buses are the program's: nothing else of it kept.)
                if let Err(e) = made {
                    self.mix_not_made(&m, &e, not_here);
                }
                continue;
            }
            let id = match made {
                Ok(id) => id,
                Err(e) => {
                    self.mix_not_made(&m, &e, not_here);
                    continue;
                }
            };
            self.give_mix(id, &m, not_here);
        }
    }

    /// Gives the mix `id` its buses and transition as saved (`m`).
    pub(super) fn give_mix(&self, id: u32, m: &Value, not_here: &mut Missing) {
        let name = m["name"].as_str().unwrap_or("");
        let by_uid = |u: &Value| {
            u.as_str()
                .and_then(|u| self.sw.input_by_uid(u))
                .map(u64::from)
        };
        if let Some(p) = by_uid(&m["program"]) {
            let _ = self.sw.mix_program(id, p as u32);
        }
        if let Some(p) = by_uid(&m["preview"]) {
            let _ = self.sw.mix_preview(id, p as u32);
        }
        for bus in ["program", "preview"] {
            if m[bus].is_string() && by_uid(&m[bus]).is_none() {
                not_here.gone("mix", name, &format!("the scene on its {bus} isn't here"));
            }
        }
        let kind = setups::transition_kind(m, &by_uid);
        if m["kind"] == "luma" && !matches!(kind, Kind::Luma { .. }) {
            not_here.gone("mix", name, "its luma wipe's pattern isn't here: a mix");
        }
        let duration = m["duration"].as_f64().unwrap_or(1.0) as f32;
        let _ = self.sw.mix_transition(id, kind, duration);
    }

    /// Keeps `mixes.json` up to date: written whenever the saved form of the mixes changes
    /// (a bus, a transition, an AUTO finishing), checked at each change of the state. And
    /// writes again, every [`SAVE_AGAIN`], what couldn't be saved.
    pub(super) fn keep_mixes_saved(self: &Arc<Self>) -> std::io::Result<()> {
        let what = "the saving of the switcher's mixes";
        let (mut version, mut last) = (0, None);
        let mut again = Instant::now();
        self.keep_thread("mixes-save", "mixes", what, move |service, rounds| {
            while let Some(api) = service.upgrade() {
                if again.elapsed() >= SAVE_AGAIN {
                    api.save_unsaved();
                    again = Instant::now();
                }
                let now = api.mixes_to_keep();
                if last.as_ref() != Some(&now) {
                    if last.is_some() {
                        api.save_mixes();
                    }
                    last = Some(now);
                }
                rounds.done();
                // (Waited without the service held: dropped by its host, it goes then,
                // not up to 5 s later on this thread.)
                drop(api);
                let Some(v) = wait_change_weak(service, version, Duration::from_secs(5)) else {
                    return;
                };
                version = v;
            }
        })
    }

    /// How an input is kept with the setup (`sources.json`, §S.28): its uid, its label and
    /// what `add_input` makes it again from (its camera or picture by uid); `None` for one
    /// kept otherwise (a scene) or not at all (a feed, a delay). `st`, `i`: the state to
    /// keep ([`Switcher::state_to_keep`]) and the input in it.
    pub(super) fn saved_input(&self, st: &Value, i: &Value) -> Option<Value> {
        let uid = |id: u64| {
            st["inputs"]
                .as_array()?
                .iter()
                .find(|i| i["id"].as_u64() == Some(id))
                .and_then(uid_in)
                .map(str::to_owned)
        };
        // One still to be made: as it was saved, in its place.
        if let Some(u) = i["id"].as_u64().and_then(|id| {
            let all = self.unrestored.lock_ok();
            all.iter().find(|u| u64::from(u.id) == id).cloned()
        }) {
            let text = |k: &str| i[k].as_str().unwrap_or("");
            return Some(as_now(u.saved, text("uid"), text("label")));
        }
        let kept = |field: &str, v: Value| {
            let mut x = json!({"uid": i["uid"], "label": i["label"]});
            x[field] = v;
            x
        };
        let src = &i["source"];
        if src["title"].is_object() {
            Some(kept("title", src["title"].clone()))
        } else if src["slideshow"].is_object() {
            let mut show = src["slideshow"].clone();
            show.as_object_mut()?.remove("now");
            Some(kept("slideshow", show))
        } else if src["ptz"].is_object() {
            let camera = uid(src["ptz"]["camera"].as_u64()?)?;
            Some(kept(
                "ptz",
                json!({"camera": camera, "preset": src["ptz"]["preset"]}),
            ))
        } else if src["virtual"].is_object() {
            let input = uid(src["virtual"]["input"].as_u64()?)?;
            Some(kept(
                "virtual",
                json!({"input": input, "view": src["virtual"]["to"]}),
            ))
        } else {
            if let Some((url, channels, downmix)) = i["id"].as_u64().and_then(|id| {
                self.media
                    .streams_in
                    .lock_ok()
                    .get(&(id as u32))
                    .map(|(u, s)| (u.clone(), s.channels(), s.downmix().is_on()))
            }) {
                let mut x = kept("stream", json!(url));
                if channels != crate::streams::CHANNELS {
                    x["channels"] = json!(channels);
                }
                if !downmix {
                    x["downmix"] = json!(false);
                }
                return Some(x);
            }
            #[cfg(feature = "ffmpeg")]
            if let Some(made) = i["id"].as_u64().and_then(|id| {
                self.media
                    .lists
                    .lock_ok()
                    .get(&(id as u32))
                    .map(|(m, _)| m.clone())
            }) {
                return Some(kept("list", made));
            }
            // Every other input too (§S.28): files, pictures, colours, sources.
            #[cfg(feature = "ffmpeg")]
            if let Some(id) = i["id"].as_u64()
                && let Some((path, _)) = self.media.players.lock_ok().get(&(id as u32))
            {
                let looping = self.media.looping.lock_ok().contains(&(id as u32));
                let mut x = kept("file", json!(path));
                x["loop"] = json!(looping);
                return Some(x);
            }
            if let Some(p) = src["picture"].as_str() {
                Some(kept("file", json!(p)))
            } else if let Some(c) = src["colour"].as_str() {
                Some(kept("colour", json!(c)))
            } else {
                src["network"].as_str().map(|n| kept("network", json!(n)))
            }
        }
    }

    /// Keeps the inputs but the scenes in the state directory (`sources.json`), their
    /// addresses whole.
    pub(super) fn save_sources(&self) {
        let saving = self.store.saving();
        let st = self.sw.state_to_keep();
        // (Those still to be made are among them, in their places.)
        let mut kept: Vec<Value> = st["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| self.saved_input(&st, i))
            .collect();
        // And the shots still waiting for their camera (unless just made).
        let shots: Vec<Value> = {
            let pending = self.pending_shots.lock_ok();
            pending
                .iter()
                .filter(|x| !is_made(x, &kept))
                .cloned()
                .collect()
        };
        kept.extend(shots);
        saving.keep(SOURCES_FILE, &Value::Array(kept));
    }

    /// Makes the saved inputs `list`, in their order (`whose`, for the log: a setup's, or the
    /// "saved" ones). One that can't be made holds its place and is tried again; so does one
    /// whose making waits on the network, made by the retry thread from now on: neither the
    /// start nor a setup's load waits for a server. (The start did, with the API not served
    /// yet.) A file on this machine's disks is waited for [`FILE_WAIT`]: one that hasn't
    /// answered by then (a share whose server is gone) is left to that thread, and so are
    /// the files after it. One no place can be held for is said in `not_here`.
    pub(super) fn restore_inputs(&self, whose: &str, list: Vec<Value>, not_here: &mut Missing) {
        let (mut later, mut disk_hangs) = (false, false);
        for x in list {
            let files = &self.media.files;
            let opens_file = MediaFiles::opens_file(&x);
            let put_off = if MediaFiles::listens(&x) {
                Some(WAITS_FOR_SENDER)
            } else if MediaFiles::opens_address(&x) || files.asks_library(&x) {
                Some(NOT_ANSWERED)
            } else {
                (disk_hangs && opens_file).then_some(DISK_NOT_ANSWERED)
            };
            // (`None`: left to the retry thread.)
            let made = if put_off.is_some() {
                None
            } else if opens_file {
                let ready = files.ready_within(&x, FILE_WAIT);
                disk_hangs = ready.is_none();
                ready.map(|ready| {
                    let ready = ready.map_err(|e| hide_in_text(&e, &x))?;
                    self.restore_ready(&x, ready)
                })
            } else {
                Some(self.restore_input(&x))
            };
            let error = match made {
                Some(Ok(_)) => continue,
                None => {
                    later = true;
                    put_off.unwrap_or(DISK_NOT_ANSWERED).to_owned()
                }
                Some(Err(e)) => {
                    idn_open_protocol::log::log(&format!(
                        "switcher: the {whose} input {} wasn't made ({e}); kept in the saved inputs",
                        x["label"].as_str().unwrap_or("?")
                    ));
                    e
                }
            };
            let label = hide_in_text(x["label"].as_str().unwrap_or("Input"), &x);
            if self.hold_place(x, error.clone()).is_none() {
                not_here.gone("input", &label, &error);
            }
        }
        if later {
            self.ask_retry();
        }
    }

    /// Puts an input in the place of the saved input `x`, which isn't here for `error`: its
    /// id, uid and label are there for all that names it, and `x` comes in there once it
    /// can be made. The id.
    pub(super) fn hold_place(&self, x: Value, error: String) -> Option<u32> {
        let label = x["label"].as_str().unwrap_or("Input").to_owned();
        let uid = uid_in(&x).map_or_else(new_uid, str::to_owned);
        // (The list held: nobody sees the place without what it is held for.)
        let mut all = self.unrestored.lock_ok();
        match self.sw.add_input_as(&label, Source::Waiting, &uid) {
            Ok(id) => {
                all.push(Unmade {
                    id,
                    saved: x,
                    error,
                });
                Some(id)
            }
            Err(e) => {
                idn_open_protocol::log::log(&format!("switcher: the saved input {label}: {e}"));
                None
            }
        }
    }

    /// Tries the saved inputs still to be made again every [`RETRY_EVERY`], and when
    /// `asked`, until the service is closed or dropped. (On a thread of their own: they may
    /// be on a slow disk; those that wait for the network or a disk are on others yet.)
    pub(super) fn keep_retrying(
        self: &Arc<Self>,
        asked: std::sync::mpsc::Receiver<()>,
    ) -> std::io::Result<()> {
        use std::sync::mpsc::RecvTimeoutError::Timeout;
        let what = "the retry of the switcher's saved inputs";
        self.keep_thread(
            "idn-switcher-restore",
            "restore",
            what,
            move |service, rounds| {
                while let Ok(()) | Err(Timeout) = asked.recv_timeout(RETRY_EVERY) {
                    // (Asked several times: tried once.)
                    while asked.try_recv().is_ok() {}
                    Self::begin_changes(service);
                    Self::retry_unrestored(service);
                    rounds.done();
                }
            },
        )
    }

    /// Asks for the saved inputs still to be made to be tried now, on their thread.
    pub(super) fn ask_retry(&self) {
        if let Some(ask) = &*self.retry_now.lock_ok() {
            let _ = ask.send(());
        }
    }

    /// The saved inputs still to be made (one from the site's library with no Node then, a
    /// file not there, a server that didn't answer) tried again. Each that opens a file, at a
    /// network address, from the library or on this machine, is tried on a thread of its
    /// own, not waited for here: a server or a disk that doesn't answer or a long fetch
    /// holds up none of the others, nor the next ask.
    /// Such a thread holds neither the service nor its engine; it stops waiting for the
    /// library, or for a sender, soon after its input is gone or the service closed, and
    /// gives any other address up as ever. One still being tried isn't tried again meanwhile.
    pub(super) fn retry_unrestored(service: &std::sync::Weak<Self>) {
        let Some((waiting, files)) = Self::to_retry(service) else {
            return;
        };
        for u in waiting {
            let Some(trying) = files.trying.begin(u.id) else {
                continue;
            };
            let library = files.asks_library(&u.saved);
            let address = MediaFiles::opens_address(&u.saved);
            if !library && !address && !MediaFiles::opens_file(&u.saved) {
                Self::retry_one(service, &files, &u, |files, x| {
                    files.make_ready(x, &|| !Self::still_waits(service, u.id))
                });
                continue;
            }
            let (of, files, id) = (service.clone(), files.clone(), u.id);
            let started = std::thread::Builder::new()
                .name("idn-switcher-try".into())
                .spawn(move || {
                    let _trying = trying;
                    Self::retry_one(&of, &files, &u, |files, x| {
                        let gone = || !Self::still_waits(&of, u.id);
                        // (A few at once: each may find the library, and fetch, for long.
                        // Of those on this machine too, but a turn that doesn't come, the
                        // others' disk hanging, isn't waited for long.)
                        let since = Instant::now();
                        let tired = || gone() || since.elapsed() >= FILE_TURN;
                        let _turn = match (library, address) {
                            (true, _) => Some(
                                files
                                    .asking
                                    .wait(u.id, LIBRARY_TRIES, &gone)
                                    .ok_or(NOT_WAITED_FOR)?,
                            ),
                            (false, true) => None,
                            (false, false) => files.opening.wait(u.id, FILE_TRIES, &tired),
                        };
                        files.make_ready(x, &gone)
                    });
                });
            if let Err(e) = started
                && let Some(api) = service.upgrade()
            {
                api.still_unmade(id, e.to_string());
            }
        }
    }

    /// The saved inputs still to be made, one after another, `make_ready` doing the waiting
    /// for each.
    #[cfg(test)]
    pub(super) fn retry_with(
        service: &std::sync::Weak<Self>,
        make_ready: impl Fn(&MediaFiles, &Value) -> Result<Ready, String>,
    ) {
        let Some((waiting, files)) = Self::to_retry(service) else {
            return;
        };
        for u in &waiting {
            Self::retry_one(service, &files, u, &make_ready);
        }
    }

    /// What is still to be made now, and where its files are found (`None`: the service is
    /// gone).
    fn to_retry(service: &std::sync::Weak<Self>) -> Option<(Vec<Unmade>, Arc<MediaFiles>)> {
        let api = service.upgrade()?;
        let waiting = api.unrestored.lock_ok().clone();
        Some((waiting, api.media.files.clone()))
    }

    /// Tries `u` again, `make_ready` doing the waiting. The service isn't held meanwhile,
    /// nor `restoring`: dropped by its host, it goes then (its engine and outputs ran on
    /// until an address gave up), and a setup loaded doesn't wait.
    fn retry_one(
        service: &std::sync::Weak<Self>,
        files: &MediaFiles,
        u: &Unmade,
        make_ready: impl Fn(&MediaFiles, &Value) -> Result<Ready, String>,
    ) {
        if !Self::still_waits(service, u.id) {
            return;
        }
        let ready = make_ready(files, &u.saved).map_err(|e| hide_in_text(&e, &u.saved));
        if let Some(api) = service.upgrade() {
            api.restore_waiting(u.id, ready);
        }
    }

    /// Whether the input `id` is still to be made: the service is there and not closed, and
    /// no other try made it, nor was it removed (by a command, or for another setup).
    fn still_waits(service: &std::sync::Weak<Self>, id: u32) -> bool {
        service
            .upgrade()
            .is_some_and(|api| api.still_to_make(id).is_some())
    }

    /// As [`still_waits`](Self::still_waits), of this service: how it is kept now.
    fn still_to_make(&self, id: u32) -> Option<Value> {
        if self.retry_now.lock_ok().is_none() {
            return None;
        }
        let saved = {
            let all = self.unrestored.lock_ok();
            all.iter().find(|u| u.id == id)?.saved.clone()
        };
        Some(as_now(saved, &self.sw.uid_of(id)?, &self.sw.label_of(id)?))
    }

    /// Makes the saved input whose place `id` holds, if it is still to be made, from what
    /// the waiting for its files got (`ready`): nothing is waited for here, with `restoring`
    /// held. It comes in at its place: what names it shows it from now on.
    fn restore_waiting(&self, id: u32, ready: Result<Ready, String>) {
        let _restoring = self.restoring.lock_ok();
        // Closed, made by another try, or removed, meanwhile.
        let Some(x) = self.still_to_make(id) else {
            return;
        };
        let made = match ready.and_then(|ready| self.restore_ready(&x, ready)) {
            Ok(made) => made,
            Err(e) => {
                self.still_unmade(id, e);
                return;
            }
        };
        let waited = {
            let mut all = self.unrestored.lock_ok();
            let before = all.len();
            all.retain(|u| u.id != id);
            all.len() < before
        };
        if !waited || made != Some(id) {
            // Removed by a command as it was made: gone with what plays into it.
            if let Some(made) = made {
                let _ = self.command_inner("remove_input", &json!({"id": made}));
            }
            return;
        }
        idn_open_protocol::log::log(&format!(
            "switcher: the saved input {} is made now",
            x["label"].as_str().unwrap_or("?")
        ));
        self.save_sources();
        self.show_changed();
    }

    /// The saved input `id` holds the place of couldn't be made again, for `error`: noted
    /// and said in the log only when that isn't why it couldn't the last time. Whether it
    /// was said.
    pub(super) fn still_unmade(&self, id: u32, error: String) -> bool {
        {
            let mut all = self.unrestored.lock_ok();
            let Some(u) = all.iter_mut().find(|u| u.id == id && u.error != error) else {
                return false;
            };
            u.error.clone_from(&error);
        }
        idn_open_protocol::log::log(&format!(
            "switcher: the saved input {} still can't be made ({error})",
            self.label_of(id)
        ));
        self.show_changed();
        true
    }

    /// The global layers whose input wasn't here, shown as saved now that it is.
    pub(super) fn place_globals(&self) {
        let waiting = self.unplaced_globals.lock_ok().clone();
        for (gid, saved) in waiting {
            let Some(input) = self.input_of_saved(&saved) else {
                continue;
            };
            let mut g = saved;
            g["source"] = json!(input);
            match crate::scene::Item::from_json(&g)
                .and_then(|def| self.sw.set_global_layer(def, false))
            {
                Ok(_) => {
                    self.unplaced_globals.lock_ok().remove(&gid);
                }
                Err(e) => {
                    idn_open_protocol::log::log(&format!("switcher: a saved global layer: {e}"));
                }
            }
        }
    }

    /// The scenes' layers whose input wasn't here, in their places now that it is.
    pub(super) fn place_layers(&self) {
        let waiting = self.unplaced_items.lock_ok().clone();
        for (scene, layers) in waiting {
            let Some(id) = self.sw.input_by_uid(&scene) else {
                continue;
            };
            if !layers
                .iter()
                .any(|l| self.input_of_saved(&l.item).is_some())
            {
                continue;
            }
            let mut items: Vec<Value> = self
                .sw
                .scene(id)
                .unwrap_or_default()
                .iter()
                .filter_map(|it| serde_json::to_value(state_schema::Layer::from(it)).ok())
                .collect();
            put_back(&mut items, &layers);
            // (Those whose input still isn't here wait on.)
            items.retain_mut(|it| {
                if !it["source"]["input"].is_string() {
                    return true;
                }
                match self.input_of_saved(it) {
                    Some(input) => {
                        it["source"] = json!(input);
                        true
                    }
                    None => false,
                }
            });
            match crate::scene::items_from_json(&Value::Array(items))
                .and_then(|items| self.sw.scene_items(id, items))
            {
                Ok(()) => {
                    let mut all = self.unplaced_items.lock_ok();
                    if let Some(left) = all.get_mut(&scene) {
                        left.retain(|l| self.input_of_saved(&l.item).is_none());
                        if left.is_empty() {
                            all.remove(&scene);
                        }
                    }
                }
                Err(e) => idn_open_protocol::log::log(&format!("switcher: a saved scene: {e}")),
            }
        }
    }

    /// The input a saved layer shows, if it is here.
    fn input_of_saved(&self, layer: &Value) -> Option<u32> {
        layer["source"]["input"]
            .as_str()
            .and_then(|u| self.sw.input_by_uid(u))
    }

    /// The title templates saved by name (`templates.json`).
    pub(super) fn saved_templates(&self) -> serde_json::Map<String, Value> {
        self.store
            .value(TEMPLATES_FILE)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }

    /// An input's label (its id when it has none).
    pub(super) fn label_of(&self, id: u32) -> String {
        self.sw.label_of(id).unwrap_or_else(|| id.to_string())
    }

    /// Keeps what the screens show in the state directory (`screens.json`).
    pub(super) fn save_screens(&self) {
        let saving = self.store.saving();
        let list: Vec<Value> = self
            .displays
            .screens()
            .iter()
            .map(|s| s.to_json())
            .collect();
        saving.keep(SCREENS_FILE, &Value::Array(list));
    }

    /// Puts the screens back as they were.
    pub(super) fn restore_screens(&self) {
        // A file that can't be read or parsed is set aside and said so, not saved over
        // at the next change.
        if let Some(list) = self.store.list(SCREENS_FILE) {
            self.give_screens(&list);
        }
    }

    /// Puts the screens of `list`, as saved, up in place of those there are.
    pub(super) fn give_screens(&self, list: &[Value]) {
        self.displays.set(
            list.iter()
                .filter_map(crate::displays::Screen::from_json)
                .collect(),
        );
    }

    /// Keeps the monitor's settings but its solos in the state directory (`monitor.json`).
    pub(super) fn save_monitor(&self) {
        let saving = self.store.saving();
        let mut m = self.sw.state()["monitor"].clone();
        if let Some(o) = m.as_object_mut() {
            o.remove("solo");
            o.remove("card_status");
        }
        // (Its saved card not opened yet: kept.)
        if m["card"].is_null()
            && let Some(wanted) = &*self.monitor_card.lock_ok()
        {
            m["card"] = json!(wanted.card);
        }
        saving.keep(MONITOR_FILE, &m);
    }

    /// Brings the monitor's settings back. A sound card that can't be opened is left off, and
    /// tried again ([`keep_monitor_card`](Self::keep_monitor_card)); the others stand
    /// without it. (None was given back then, and the next change saved them as gone.)
    pub(super) fn restore_monitor(&self) {
        if let Some(m) = self.store.value(MONITOR_FILE) {
            self.give_monitor(&m);
        }
    }

    /// Gives the monitor its settings `m`, as saved.
    pub(super) fn give_monitor(&self, m: &Value) {
        let r = self.sw.monitor(
            m["preview"].as_bool(),
            None,
            m["volume_db"].as_f64().map(|v| v as f32),
            m["mute"].as_bool(),
            None,
        );
        if let Err(e) = r {
            idn_open_protocol::log::log(&format!("switcher: the monitor: {e}"));
        }
        if let Some(card) = m["card"].as_str()
            && let Err(error) = self.open_monitor_card(card)
        {
            idn_open_protocol::log::log(&format!("switcher: the monitor: {error} (tried again)"));
            let card = card.to_owned();
            *self.monitor_card.lock_ok() = Some(CardWanted { card, error });
        }
    }

    fn open_monitor_card(&self, card: &str) -> Result<(), String> {
        let card = Some(Some(card.to_owned()));
        self.sw.monitor(None, None, None, None, card)
    }

    /// Tries the monitor's saved card that couldn't be opened again, less and less often
    /// ([`CARD_WAITS`]), until it opens or a command sets the card. (Nothing to do, and no
    /// thread, when it did open.)
    pub(super) fn keep_monitor_card(self: &Arc<Self>) -> std::io::Result<()> {
        if self.monitor_card.lock_ok().is_none() {
            return Ok(());
        }
        let what = "the retry of the monitor's saved sound card";
        let mut waits = Backoff::new(CARD_WAITS.0, CARD_WAITS.1);
        let mut next = Instant::now() + waits.next();
        self.keep_thread(
            "idn-switcher-monitor-card",
            "monitor_card",
            what,
            move |service, rounds| {
                loop {
                    std::thread::sleep(STILL_WANTED);
                    let Some(api) = service.upgrade().filter(|api| !api.is_closing()) else {
                        return;
                    };
                    if api.monitor_card.lock_ok().is_none() {
                        return;
                    }
                    if Instant::now() >= next {
                        // (The next one set first: a panic in this one doesn't bring it on.)
                        next = Instant::now() + waits.next();
                        api.try_monitor_card();
                        rounds.done();
                    }
                }
            },
        )
    }

    /// One try of the monitor's card still wanted.
    fn try_monitor_card(&self) {
        let _opening = self.monitor_opening.lock_ok();
        // (Set by a command meanwhile: that stands.)
        let Some(wanted) = self.monitor_card.lock_ok().clone() else {
            return;
        };
        match self.open_monitor_card(&wanted.card) {
            Ok(()) => {
                *self.monitor_card.lock_ok() = None;
                idn_open_protocol::log::log("switcher: the monitor's saved sound card is open now");
            }
            Err(error) if error != wanted.error => {
                idn_open_protocol::log::log(&format!(
                    "switcher: the monitor: {error} (tried again)"
                ));
                let card = wanted.card;
                *self.monitor_card.lock_ok() = Some(CardWanted { card, error });
            }
            Err(_) => return,
        }
        self.show_changed();
    }

    /// Keeps the compositor's chroma setting in the state directory (`chroma.json`).
    pub(super) fn save_chroma(&self) {
        let saving = self.store.saving();
        let p = self.sw.compositor_chroma();
        let v = json!({
            "setting": p.setting.name(),
            "graphics_422": p.graphics_422,
            "hold_s": p.hold_s,
        });
        saving.keep(CHROMA_FILE, &v);
    }

    /// Brings the compositor's chroma setting back (§S.2a).
    pub(super) fn restore_chroma(&self) {
        if let Some(v) = self.store.value(CHROMA_FILE) {
            self.give_chroma(&v);
        }
    }

    /// Gives the compositor its chroma setting `v`, as saved.
    pub(super) fn give_chroma(&self, v: &Value) {
        let setting = v["setting"]
            .as_str()
            .and_then(|s| crate::chroma::ChromaSetting::parse(s).ok());
        let r = self.sw.set_compositor_chroma(
            setting,
            v["graphics_422"].as_bool(),
            v["hold_s"].as_f64().map(|h| h as f32),
        );
        if let Err(e) = r {
            idn_open_protocol::log::log(&format!("switcher: the compositor's chroma: {e}"));
        }
    }

    /// Keeps how the compositor mixes in the state directory (`mixing.json`).
    pub(super) fn save_mixing(&self) {
        let saving = self.store.saving();
        let p = self.sw.compositor_mixing();
        let v = json!({
            "setting": p.setting.name(),
            "knee": p.shoulder.knee,
            "peak_nits": p.peak_nits(),
        });
        saving.keep(MIXING_FILE, &v);
    }

    /// Gives the compositor how it mixes, `v`, as saved. (At the start it is given with the
    /// engine's settings: [`mixing_saved`].)
    pub(super) fn give_mixing(&self, v: &Value) {
        let p = mixing_saved(v, self.sw.compositor_mixing());
        let (knee, peak) = (p.shoulder.knee, p.peak_nits());
        if let Err(e) = (self.sw).set_compositor_mixing(Some(p.setting), Some(knee), Some(peak)) {
            idn_open_protocol::log::log(&format!("switcher: the compositor's mixing: {e}"));
        }
    }

    /// Keeps the frame clock's setting in the state directory (`clock.json`).
    pub(super) fn save_clock(&self) {
        let saving = self.store.saving();
        let v = json!({
            "follow": if self.sw.frame_clock_own() { "own" } else { "auto" },
            "frame_sync": self.sw.frame_sync(),
        });
        saving.keep(CLOCK_FILE, &v);
    }

    /// Brings the frame clock's setting back.
    pub(super) fn restore_clock(&self) {
        if let Some(v) = self.store.value(CLOCK_FILE) {
            self.give_clock(&v);
        }
    }

    /// Gives the frame clock its setting `v`, as saved.
    pub(super) fn give_clock(&self, v: &Value) {
        let _ = self.sw.set_frame_clock(v["follow"].as_str() == Some("own"));
        // (A file from before the setting: on.)
        let _ = self
            .sw
            .set_frame_sync(v["frame_sync"].as_bool().unwrap_or(true));
    }

    /// Keeps what is set of the memory for delayed pictures in the state directory
    /// (`delay-memory.json`); null: as the switcher is started.
    pub(super) fn save_delay_memory(&self) {
        let saving = self.store.saving();
        let m = self.sw.delay_memory();
        let v = json!({
            "whole": m.whole,
            "held_mb": m.held_mb,
            "delay_mb": m.delay_mb,
            "gpu_mb": m.gpu_mb,
            "gpu_total_mb": m.gpu_total_mb,
        });
        saving.keep(DELAY_MEMORY_FILE, &v);
    }

    /// Brings it back.
    pub(super) fn restore_delay_memory(&self) {
        if let Some(v) = self.store.value(DELAY_MEMORY_FILE) {
            self.give_delay_memory(&v);
        }
    }

    /// Gives the switcher `v` of it, as saved.
    pub(super) fn give_delay_memory(&self, v: &Value) {
        let mb = |k: &str| v[k].as_u64().and_then(|n| u32::try_from(n).ok());
        self.sw.take_delay_memory(crate::DelayMemory {
            whole: v["whole"].as_bool(),
            held_mb: mb("held_mb"),
            delay_mb: mb("delay_mb"),
            gpu_mb: mb("gpu_mb"),
            gpu_total_mb: mb("gpu_total_mb"),
        });
    }

    /// Keeps how sources are found in the state directory (`network.json`).
    pub(super) fn save_network(&self) {
        let saving = self.store.saving();
        let v = json!({"mdns_fallback": self.sw.mdns_fallback_set()});
        saving.keep(NETWORK_FILE, &v);
    }

    /// Brings back how sources are found.
    pub(super) fn restore_network(&self) {
        if let Some(v) = self.store.value(NETWORK_FILE) {
            self.give_network(&v);
        }
    }

    /// Sets how sources are found to `v`, as saved.
    pub(super) fn give_network(&self, v: &Value) {
        let _ = self.sw.mdns_fallback(v["mdns_fallback"].as_bool());
    }

    /// Keeps the timers' names and modes in the state directory (`timers.json`).
    pub(super) fn save_timers(&self) {
        let saving = self.store.saving();
        let timers: Vec<Value> = self.sw.state()["timers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| json!({"name": t["name"], "mode": t["mode"]}))
            .collect();
        saving.keep(TIMERS_FILE, &Value::Array(timers));
    }

    /// Brings the `saved` timers back, stopped at their start; one that can't be is said in
    /// `not_here`.
    pub(super) fn restore_timers(&self, saved: Vec<Value>, not_here: &mut Missing) {
        for t in saved {
            let m = &t["mode"];
            let v = if m == "up" {
                json!({"mode": "up"})
            } else if let Some(at) = m["until"].as_str() {
                json!({"mode": "until", "until": at})
            } else {
                json!({"mode": "down", "seconds": m["down"]})
            };
            if let Err(e) = timer_mode(&v).and_then(|mode| {
                self.sw
                    .timer(t["name"].as_str().unwrap_or(""), TimerAction::Set(mode))
            }) {
                idn_open_protocol::log::log(&format!("switcher: a saved timer: {e}"));
                not_here.gone("timer", t["name"].as_str().unwrap_or(""), &e);
            }
        }
    }

    /// Brings the saved inputs back, each under its uid and label. Whether there was a
    /// file of them.
    pub(super) fn restore_sources(&self) -> bool {
        // A file that can't be read or parsed is set aside and said so, not saved over
        // at the next change.
        let Some(saved) = self.store.list(SOURCES_FILE) else {
            return false;
        };
        self.add_sources(saved, &mut Missing::default());
        true
    }

    /// Makes the `saved` inputs beside those here, each under its uid and label.
    pub(super) fn add_sources(&self, saved: Vec<Value>, not_here: &mut Missing) {
        // The network sources here (given at this start, or added before the file could be
        // read): each is the first saved input of its source, not another beside it; one
        // named by hand since keeps its name.
        let mut given: Vec<(u64, String, bool)> = self.sw.state_to_keep()["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| {
                let source = i["source"]["network"].as_str()?;
                Some((
                    i["id"].as_u64()?,
                    source.to_owned(),
                    i["label"].as_str() != Some(source),
                ))
            })
            .collect();
        let mut left = Vec::new();
        for x in saved {
            if let Some(k) = x["network"]
                .as_str()
                .and_then(|n| given.iter().position(|(_, g, _)| g == n))
            {
                let (id, _, named) = given.remove(k);
                if let Some(uid) = uid_in(&x) {
                    let label = x["label"].as_str().filter(|_| !named);
                    self.sw.take_uid(id as u32, uid, label);
                }
                continue;
            }
            left.push(x);
        }
        self.restore_inputs("saved", left, not_here);
    }

    /// Lets go of what the files keep for inputs that are gone for good: removed in an
    /// earlier run, so no undo brings them back. (Called at start, once the saved inputs
    /// and scenes are read; what an embedding program's own inputs had is kept, as it adds
    /// them later.)
    pub(super) fn forget_gone_inputs(&self) {
        let mut here: std::collections::BTreeSet<String> =
            self.sw.input_names().into_iter().map(|i| i.uid).collect();
        here.extend(
            self.pending_shots
                .lock_ok()
                .iter()
                .filter_map(uid_in)
                .map(str::to_owned),
        );
        for file in SETTING_FILES {
            let saving = self.store.saving();
            let Some(Value::Object(mut kept)) = self.store.value(file) else {
                continue;
            };
            let had = kept.len();
            kept.retain(|uid, _| {
                here.contains(uid) || uid.starts_with(crate::engine::UID_OF_LABEL)
            });
            if kept.len() < had {
                saving.keep(file, &Value::Object(kept));
            }
        }
    }

    /// Brings the `saved` scenes back: each made again under its uid and label, then its
    /// items, their inputs found by uid (an item whose input isn't there is left out). What
    /// isn't as saved is said in `not_here`.
    pub(super) fn restore_scenes(&self, saved: Vec<Value>, not_here: &mut Missing) {
        let made: Vec<(u32, &Value)> = saved
            .iter()
            .filter_map(|sc| {
                let label = sc["label"].as_str().unwrap_or("Scene");
                let uid = uid_in(sc).map_or_else(new_uid, str::to_owned);
                match self.sw.add_input_as(label, Source::Scene, &uid) {
                    Ok(id) => Some((id, &sc["items"])),
                    Err(e) => {
                        idn_open_protocol::log::log(&format!("switcher: a saved scene: {e}"));
                        not_here.gone("scene", label, &e.to_string());
                        None
                    }
                }
            })
            .collect();
        let inputs = self.sw.input_names();
        let by_uid = |u: &str| inputs.iter().find(|i| i.uid == u).map(|i| i.id);
        let globals: Vec<u32> = self.sw.global_layers().iter().map(|g| g.id).collect();
        for (id, items) in made {
            let (scene_uid, scene_label) = inputs
                .iter()
                .find(|i| i.id == id)
                .map(|i| (i.uid.clone(), i.label.clone()))
                .unwrap_or_default();
            let mut unplaced = Vec::new();
            // The layer just under the one looked at.
            let mut under = None;
            let items: Vec<Value> = items
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|it| {
                    let mut it = it.clone();
                    // A copy of a global layer that is gone: left out.
                    if it["global"]
                        .as_u64()
                        .is_some_and(|g| !globals.contains(&(g as u32)))
                    {
                        return None;
                    }
                    let below = under;
                    under = it["id"].as_u64().or(under);
                    if let Some(l) = it["source"]["input"].as_str() {
                        match by_uid(l) {
                            Some(i) => it["source"] = json!(i),
                            None => {
                                // (Kept for the save, not dropped for good.)
                                unplaced.push(Unplaced {
                                    below,
                                    item: it.clone(),
                                });
                                return None;
                            }
                        }
                    }
                    Some(it)
                })
                .collect();
            if !unplaced.is_empty() {
                idn_open_protocol::log::log(&format!(
                    "switcher: scene {scene_label}: {} item(s) whose input isn't here, kept in the saved scenes",
                    unplaced.len()
                ));
                let why = format!("{} layer(s) whose input isn't here", unplaced.len());
                not_here.waits("scene", &scene_label, &why);
                self.unplaced_items.lock_ok().insert(scene_uid, unplaced);
            }
            match crate::scene::items_from_json(&Value::Array(items))
                .and_then(|items| self.sw.scene_items(id, items))
            {
                Ok(()) => {}
                Err(e) => {
                    idn_open_protocol::log::log(&format!("switcher: a saved scene: {e}"));
                    not_here.gone("scene", &scene_label, &e);
                }
            }
        }
    }

    /// Makes a saved preset input or virtual shot (§S.21) if its camera, by uid, is here:
    /// whether it is now (made, or failed for good). One that failed for a reason that isn't
    /// its own waits on, and is said once.
    pub(super) fn make_shot(&self, x: &Value) -> bool {
        let label = x["label"].as_str().unwrap_or("Shot");
        let by_uid = |u: &Value| u.as_str().and_then(|u| self.sw.input_by_uid(u));
        let source = if x["ptz"].is_object() {
            by_uid(&x["ptz"]["camera"]).map(|camera| Source::Ptz {
                camera,
                preset: x["ptz"]["preset"].as_u64().unwrap_or(1).min(255) as u8,
            })
        } else {
            by_uid(&x["virtual"]["input"]).map(|input| Source::Virtual {
                input,
                view: view_from_json(&x["virtual"]["view"]),
            })
        };
        let Some(src) = source else {
            return false;
        };
        let uid = uid_in(x).map_or_else(new_uid, str::to_owned);
        let Err(e) = self.sw.add_input_as(label, src, &uid) else {
            self.shot_troubles.over(&uid);
            return true;
        };
        if self.shot_troubles.is_new(&uid, &e.to_string()) {
            idn_open_protocol::log::log(&format!("switcher: a saved shot {label:?}: {e}"));
        }
        e.kind() == std::io::ErrorKind::InvalidInput
    }

    /// Makes the pending shots whose camera is here now. They stay in the list until they
    /// are made: a save meanwhile keeps them. (Taken out while each was looked at, a save
    /// just then wrote the inputs without them, and they were gone at the next start.)
    pub(super) fn make_pending_shots(&self) {
        // (With the setups' count, read with the list held: a setup loaded meanwhile has
        // its own list, left alone.)
        let count = || self.setup_gen.load(std::sync::atomic::Ordering::Relaxed);
        let (loaded, pending) = {
            let shots = self.pending_shots.lock_ok();
            (count(), shots.clone())
        };
        let made: Vec<Value> = pending.into_iter().filter(|x| self.make_shot(x)).collect();
        if made.is_empty() {
            return;
        }
        {
            let mut shots = self.pending_shots.lock_ok();
            if count() == loaded {
                shots.retain(|x| !made.contains(x));
            }
        }
        // What waited for them shows them. (Not while a setup is loaded: it puts its own in.)
        {
            let _restoring = self.restoring.lock_ok();
            self.place_globals();
            self.place_layers();
        }
        self.save_sources();
        self.save_globals();
        self.save_scenes();
    }

    /// Makes the pending shots whose camera has appeared (checked at each change).
    pub(super) fn keep_pending_shots(self: &Arc<Self>) -> std::io::Result<()> {
        let what = "the making of saved shots whose camera came";
        let mut version = 0;
        self.keep_thread("shots-pending", "shots", what, move |service, rounds| {
            while let Some(api) = service.upgrade() {
                api.make_pending_shots();
                rounds.done();
                // (Waited without the service held: dropped by its host, it goes then,
                // not up to 5 s later on this thread.)
                drop(api);
                let Some(v) = wait_change_weak(service, version, Duration::from_secs(5)) else {
                    return;
                };
                version = v;
            }
        })
    }
}
