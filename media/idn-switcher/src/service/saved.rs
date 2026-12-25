//! What the switcher keeps in its state directory between runs: scenes, mixes, inputs
//! (`sources.json`), screens, the monitor, timers; restored at start, saved shots made
//! once their camera appears.
//!
//! Every input has a `uid` here, made when it is added and kept for good: the files name
//! inputs by it, never by their label (two inputs may have the same one).

use super::media::{NOT_WAITED_FOR, Ready};
use super::*;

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

impl Service {
    /// Keeps the scenes in the state directory (`scenes.json`), each item's input named by
    /// its uid so they come back after a restart (§S.12).
    pub(super) fn save_scenes(&self) {
        let _saving = self.saving.lock_ok();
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
        let _ = Self::write_state_file(SCENES_FILE, &Value::Array(scenes));
    }

    /// Keeps the global layers' definitions in the state directory (`global-layers.json`,
    /// §S.5), each one's input by its uid (one that wasn't here at the start as it was
    /// saved, until the layer is set again).
    pub(super) fn save_globals(&self) {
        let _saving = self.saving.lock_ok();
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
        let _ = Self::write_state_file(GLOBALS_FILE, &Value::Array(list));
    }

    /// Brings the `saved` global layers back (before the scenes, whose copies name them),
    /// their inputs by uid, under their ids; the ones there are now go first. One whose
    /// input isn't here shows nothing (kept as saved for the next save).
    pub(super) fn restore_globals(&self, saved: Vec<Value>) {
        for g in self.sw.global_layers() {
            let _ = self.sw.remove_global_layer(g.id);
        }
        self.unplaced_globals.lock_ok().clear();
        for g in saved {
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
                            "switcher: global layer {id} ({}): its input isn't here; it shows nothing",
                            g["name"].as_str().unwrap_or("")
                        ));
                        self.unplaced_globals.lock_ok().insert(u64::from(id), g);
                    }
                }
                Err(e) => {
                    idn_open_protocol::log::log(&format!("switcher: a saved global layer: {e}"))
                }
            }
        }
    }

    /// Keeps the multiview's layout and whether it is sent (`multiview.json`, §S.7): its
    /// tiles' inputs and scenes by uid, mixes by name (`null`: the default layout).
    pub(super) fn save_multiview(&self) {
        let _saving = self.saving.lock_ok();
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
        let _ = Self::write_state_file(
            MULTIVIEW_FILE,
            &json!({"output": mv["output"], "tiles": tiles}),
        );
    }

    /// Brings the multiview back as kept (after the mixes): its layout (tiles whose input,
    /// scene or mix isn't here left out) and, if kept, whether it is sent (`at_start`: only
    /// turned on, so a program started with its multiview sent keeps it).
    pub(super) fn restore_multiview(&self, at_start: bool) {
        let Some(saved) = load_saved_value(MULTIVIEW_FILE) else {
            return;
        };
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
                                Err(e) => idn_open_protocol::log::log(&format!(
                                    "switcher: a saved multiview tile: {e}"
                                )),
                            }
                        }
                        None => idn_open_protocol::log::log(&format!(
                            "switcher: the multiview's tile {} left out: its {} isn't here",
                            t["rect"],
                            t["kind"].as_str().unwrap_or("input")
                        )),
                    }
                }
                Some(out)
            }
            _ => None,
        };
        if let Err(e) = self.sw.set_multiview_layout(tiles) {
            idn_open_protocol::log::log(&format!("switcher: the saved multiview: {e}"));
        }
        if let Some(on) = saved["output"].as_bool().filter(|on| *on || !at_start)
            && let Err(e) = self.sw.multiview_output(on)
        {
            idn_open_protocol::log::log(&format!("switcher: the multiview's output: {e}"));
        }
    }

    /// Keeps the mixes' names and formats in the state directory (`mixes.json`).
    pub(super) fn save_mixes(&self) {
        let _saving = self.saving.lock_ok();
        let mixes = saved_mixes(&self.sw.state_to_keep());
        let _ = Self::write_state_file(MIXES_FILE, &mixes);
    }

    /// Brings the `saved` mixes back, their buses' inputs found by uid, and their transition
    /// (a luma wipe's pattern by uid too: one whose pattern isn't here comes back as a mix).
    pub(super) fn restore_mixes(&self, saved: Vec<Value>) {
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
                    idn_open_protocol::log::log(&format!("switcher: a saved mix: {e}"));
                }
                continue;
            }
            let id = match made {
                Ok(id) => id,
                Err(e) => {
                    idn_open_protocol::log::log(&format!("switcher: a saved mix: {e}"));
                    continue;
                }
            };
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
            let kind = setups::transition_kind(&m, &by_uid);
            let duration = m["duration"].as_f64().unwrap_or(1.0) as f32;
            let _ = self.sw.mix_transition(id, kind, duration);
        }
    }

    /// Keeps `mixes.json` up to date: written whenever the saved form of the mixes changes
    /// (a bus, a transition, an AUTO finishing), checked at each change of the state.
    pub(super) fn keep_mixes_saved(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("mixes-save".into())
            .spawn(move || {
                let (mut version, mut last) = (0, None);
                while let Some(api) = weak.upgrade() {
                    let now = saved_mixes(&api.sw.state_to_keep());
                    if last.as_ref() != Some(&now) {
                        if last.is_some() {
                            api.save_mixes();
                        }
                        last = Some(now);
                    }
                    // (Waited without the service held: dropped by its host, it goes then,
                    // not up to 5 s later on this thread.)
                    drop(api);
                    let Some(v) = wait_change_weak(&weak, version, Duration::from_secs(5)) else {
                        return;
                    };
                    version = v;
                }
            })
            .expect("a thread");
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
            if let Some(url) = i["id"].as_u64().and_then(|id| {
                self.media
                    .streams_in
                    .lock_ok()
                    .get(&(id as u32))
                    .map(|(u, _)| u.clone())
            }) {
                return Some(kept("stream", json!(url)));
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
        let _saving = self.saving.lock_ok();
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
        let _ = Self::write_state_file(SOURCES_FILE, &Value::Array(kept));
    }

    /// Makes the saved inputs `list`, in their order (`whose`, for the log: a setup's, or the
    /// "saved" ones). One that can't be made holds its place and is tried again; so does one
    /// whose making waits on the network, made by the retry thread from now on: neither the
    /// start nor a setup's load waits for a server. (The start did, with the API not served
    /// yet.)
    pub(super) fn restore_inputs(&self, whose: &str, list: Vec<Value>) {
        let mut later = false;
        for x in list {
            let error = if MediaFiles::opens_address(&x) || self.media.files.asks_library(&x) {
                later = true;
                NOT_ANSWERED.to_owned()
            } else {
                let Err(e) = self.restore_input(&x) else {
                    continue;
                };
                idn_open_protocol::log::log(&format!(
                    "switcher: the {whose} input {} wasn't made ({e}); kept in the saved inputs",
                    x["label"].as_str().unwrap_or("?")
                ));
                e
            };
            self.hold_place(x, error);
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
    /// be on a slow disk; those that wait for the network are on others yet.)
    pub(super) fn keep_retrying(self: &Arc<Self>, asked: std::sync::mpsc::Receiver<()>) {
        use std::sync::mpsc::RecvTimeoutError::Timeout;
        let weak = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("idn-switcher-restore".into())
            .spawn(move || {
                while let Ok(()) | Err(Timeout) = asked.recv_timeout(RETRY_EVERY) {
                    // (Asked several times: tried once.)
                    while asked.try_recv().is_ok() {}
                    Self::retry_unrestored(&weak);
                }
            })
            .expect("a thread");
    }

    /// Asks for the saved inputs still to be made to be tried now, on their thread.
    pub(super) fn ask_retry(&self) {
        if let Some(ask) = &*self.retry_now.lock_ok() {
            let _ = ask.send(());
        }
    }

    /// The saved inputs still to be made (one from the site's library with no Node then, a
    /// file not there, a server that didn't answer) tried again. Each at a network address
    /// or from the library is tried on a thread of its own, not waited for here: a server
    /// that doesn't answer or a long fetch holds up none of the others, nor the next ask.
    /// Such a thread holds neither the service nor its engine; it stops waiting for the
    /// library soon after its input is gone or the service closed, and gives an address up
    /// as ever. One still being tried isn't tried again meanwhile.
    pub(super) fn retry_unrestored(service: &std::sync::Weak<Self>) {
        let Some((waiting, files)) = Self::to_retry(service) else {
            return;
        };
        for u in waiting {
            let Some(trying) = files.trying.begin(u.id) else {
                continue;
            };
            let library = files.asks_library(&u.saved);
            if !library && !MediaFiles::opens_address(&u.saved) {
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
                        // (A few at once: each may find the library, and fetch, for long.)
                        let _asking = match library {
                            true => Some(
                                files
                                    .asking
                                    .wait(u.id, LIBRARY_TRIES, &gone)
                                    .ok_or(NOT_WAITED_FOR)?,
                            ),
                            false => None,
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

    /// The saved inputs still to be made, as problems (§S.37).
    pub(super) fn unrestored_problems(&self) -> Vec<Value> {
        let waiting = self.unrestored.lock_ok().clone();
        waiting
            .iter()
            .filter_map(|u| {
                let label = hide_in_text(&self.sw.label_of(u.id)?, &u.saved);
                Some(idn_web::problems::problem(
                    "input_not_restored",
                    "warning",
                    &format!("the saved input {label} isn't here yet: {}", u.error),
                    json!({"input": u.id, "label": label, "uid": self.sw.uid_of(u.id),
                        "error": u.error}),
                ))
            })
            .collect()
    }

    /// The global layers whose input wasn't here, shown as saved now that it is.
    fn place_globals(&self) {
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
    fn place_layers(&self) {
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
        load_saved_value(TEMPLATES_FILE)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }

    /// An input's label (its id when it has none).
    pub(super) fn label_of(&self, id: u32) -> String {
        self.sw.label_of(id).unwrap_or_else(|| id.to_string())
    }

    /// Writes a file of the state directory, readable by this account only (inputs' and
    /// titles' addresses hold passwords, a show's cues stream keys).
    pub(super) fn write_state_file(name: &str, v: &Value) -> Result<(), String> {
        // Whole or not at all: written in place, a crash mid-write lost the inputs.
        idn_common::fsutil::write_private(&state_dir().join(name), v.to_string().as_bytes())
            .map_err(|e| format!("saving {name}: {e}"))
    }

    /// Keeps what the screens show in the state directory (`screens.json`).
    pub(super) fn save_screens(&self) {
        let _saving = self.saving.lock_ok();
        let list: Vec<Value> = self
            .displays
            .screens()
            .iter()
            .map(|s| s.to_json())
            .collect();
        let _ = std::fs::create_dir_all(state_dir()).and_then(|()| {
            idn_common::fsutil::write(
                state_dir().join(SCREENS_FILE),
                Value::Array(list).to_string(),
            )
        });
    }

    /// Puts the screens back as they were.
    pub(super) fn restore_screens(&self) {
        // A file that can't be read or parsed is set aside and said so, not saved over
        // at the next change.
        let list = match load_saved_list(SCREENS_FILE) {
            Some(v) => v,
            None => return,
        };
        self.displays.set(
            list.iter()
                .filter_map(crate::displays::Screen::from_json)
                .collect(),
        );
    }

    /// Keeps the monitor's settings but its solos in the state directory (`monitor.json`).
    pub(super) fn save_monitor(&self) {
        let _saving = self.saving.lock_ok();
        let mut m = self.sw.state()["monitor"].clone();
        if let Some(o) = m.as_object_mut() {
            o.remove("solo");
            o.remove("card_status");
        }
        let _ = std::fs::create_dir_all(state_dir()).and_then(|()| {
            idn_common::fsutil::write(state_dir().join(MONITOR_FILE), m.to_string())
        });
    }

    /// Brings the monitor's settings back (a sound card that can't be opened is left off).
    pub(super) fn restore_monitor(&self) {
        let Some(m) = load_saved_value(MONITOR_FILE) else {
            return;
        };
        let card = m["card"].as_str().map(str::to_owned);
        let r = self.sw.monitor(
            m["preview"].as_bool(),
            None,
            m["volume_db"].as_f64().map(|v| v as f32),
            m["mute"].as_bool(),
            Some(card),
        );
        if let Err(e) = r {
            idn_open_protocol::log::log(&format!("switcher: the monitor: {e}"));
        }
    }

    /// Keeps the compositor's chroma setting in the state directory (`chroma.json`).
    pub(super) fn save_chroma(&self) {
        let _saving = self.saving.lock_ok();
        let p = self.sw.compositor_chroma();
        let v = json!({
            "setting": p.setting.name(),
            "graphics_422": p.graphics_422,
            "hold_s": p.hold_s,
        });
        let _ = std::fs::create_dir_all(state_dir())
            .and_then(|()| idn_common::fsutil::write(state_dir().join(CHROMA_FILE), v.to_string()));
    }

    /// Brings the compositor's chroma setting back (§S.2a).
    pub(super) fn restore_chroma(&self) {
        let Some(v) = load_saved_value(CHROMA_FILE) else {
            return;
        };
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

    /// Keeps the frame clock's setting in the state directory (`clock.json`).
    pub(super) fn save_clock(&self) {
        let _saving = self.saving.lock_ok();
        let v = json!({
            "follow": if self.sw.frame_clock_own() { "own" } else { "auto" },
            "frame_sync": self.sw.frame_sync(),
        });
        let _ = std::fs::create_dir_all(state_dir())
            .and_then(|()| idn_common::fsutil::write(state_dir().join(CLOCK_FILE), v.to_string()));
    }

    /// Brings the frame clock's setting back.
    pub(super) fn restore_clock(&self) {
        if let Some(v) = load_saved_value(CLOCK_FILE) {
            let _ = self.sw.set_frame_clock(v["follow"].as_str() == Some("own"));
            // (A file from before the setting: on.)
            let _ = self
                .sw
                .set_frame_sync(v["frame_sync"].as_bool().unwrap_or(true));
        }
    }

    /// Keeps the timers' names and modes in the state directory (`timers.json`).
    pub(super) fn save_timers(&self) {
        let _saving = self.saving.lock_ok();
        let timers: Vec<Value> = self.sw.state()["timers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| json!({"name": t["name"], "mode": t["mode"]}))
            .collect();
        let _ = std::fs::create_dir_all(state_dir()).and_then(|()| {
            idn_common::fsutil::write(
                state_dir().join(TIMERS_FILE),
                Value::Array(timers).to_string(),
            )
        });
    }

    /// Brings the saved timers back, stopped at their start.
    pub(super) fn restore_timers(&self) {
        // A file that can't be read or parsed is set aside and said so, not saved over
        // at the next change.
        let saved = match load_saved_list(TIMERS_FILE) {
            Some(v) => v,
            None => return,
        };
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
            }
        }
    }

    /// Brings the saved inputs back, each under its uid and label. Whether there was a
    /// file of them.
    pub(super) fn restore_sources(&self) -> bool {
        // A file that can't be read or parsed is set aside and said so, not saved over
        // at the next change.
        let Some(saved) = load_saved_list(SOURCES_FILE) else {
            return false;
        };
        // The network sources given at this start (the only inputs yet): each is the first
        // saved input of its source, not another beside it.
        let mut given: Vec<(u64, String)> = self.sw.state_to_keep()["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| {
                Some((
                    i["id"].as_u64()?,
                    i["source"]["network"].as_str()?.to_owned(),
                ))
            })
            .collect();
        let mut left = Vec::new();
        for x in saved {
            if let Some(k) = x["network"]
                .as_str()
                .and_then(|n| given.iter().position(|(_, g)| g == n))
            {
                let (id, _) = given.remove(k);
                if let Some(uid) = uid_in(&x) {
                    self.sw.take_uid(id as u32, uid, x["label"].as_str());
                }
                continue;
            }
            left.push(x);
        }
        self.restore_inputs("saved", left);
        true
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
            let Some(Value::Object(mut kept)) = load_saved_value(file) else {
                continue;
            };
            let had = kept.len();
            kept.retain(|uid, _| {
                here.contains(uid) || uid.starts_with(crate::engine::UID_OF_LABEL)
            });
            if kept.len() < had {
                let _ = Self::write_state_file(file, &Value::Object(kept));
            }
        }
    }

    /// Brings the `saved` scenes back: each made again under its uid and label, then its
    /// items, their inputs found by uid (an item whose input isn't there is left out).
    pub(super) fn restore_scenes(&self, saved: Vec<Value>) {
        let made: Vec<(u32, &Value)> = saved
            .iter()
            .filter_map(|sc| {
                let label = sc["label"].as_str().unwrap_or("Scene");
                let uid = uid_in(sc).map_or_else(new_uid, str::to_owned);
                let id = self.sw.add_input_as(label, Source::Scene, &uid).ok()?;
                Some((id, &sc["items"]))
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
                self.unplaced_items.lock_ok().insert(scene_uid, unplaced);
            }
            match crate::scene::items_from_json(&Value::Array(items))
                .and_then(|items| self.sw.scene_items(id, items))
            {
                Ok(()) => {}
                Err(e) => idn_open_protocol::log::log(&format!("switcher: a saved scene: {e}")),
            }
        }
    }

    /// Makes a saved preset input or virtual shot (§S.21) if its camera, by uid, is here:
    /// whether it is now (made, or failed for good).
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
        if let Err(e) = self.sw.add_input_as(label, src, &uid) {
            idn_open_protocol::log::log(&format!("switcher: a saved shot {label:?}: {e}"));
        }
        true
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
    pub(super) fn keep_pending_shots(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("shots-pending".into())
            .spawn(move || {
                let mut version = 0;
                while let Some(api) = weak.upgrade() {
                    api.make_pending_shots();
                    // (Waited without the service held: dropped by its host, it goes then,
                    // not up to 5 s later on this thread.)
                    drop(api);
                    let Some(v) = wait_change_weak(&weak, version, Duration::from_secs(5)) else {
                        return;
                    };
                    version = v;
                }
            })
            .expect("a thread");
    }
}

/// A saved file of the switcher's state: `None` when there is none, or (said in the log,
/// the file set aside) when it can't be read or parsed.
pub(super) fn load_saved_value(file: &str) -> Option<Value> {
    load_state(&state_dir().join(file))
}

/// As [`load_saved_value`], for a file that holds a list.
pub(super) fn load_saved_list(file: &str) -> Option<Vec<Value>> {
    load_state(&state_dir().join(file))
}

/// A saved file read back as `T`: `None` when there is none, or (said in the log, the
/// file set aside, so the next save can't write over it) when it can't be read.
pub(crate) fn load_state<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Option<T> {
    idn_common::fsutil::load_json(path).unwrap_or_else(|e| {
        idn_open_protocol::log::log(&format!("switcher: {e}"));
        None
    })
}
