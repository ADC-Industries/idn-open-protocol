//! Setups: saved and loaded, inputs restored, undo.

use super::kept_program::Part;
use super::media::Ready;
use super::saved::{made_from, new_uid, uid_in};
use super::*;

/// Gives an input a saved setting.
type Apply = fn(&Switcher, u32, &Value) -> Result<(), String>;

/// How long after a saved setting couldn't be given back it is tried again.
const TRY_AGAIN: Duration = Duration::from_secs(4);

/// How long a setup's save waits for the threads that keep the inputs' settings.
const FLUSH_WITHIN: Duration = Duration::from_secs(2);

/// How long a setup's load waits for its inputs' settings to be given, to answer which
/// couldn't be. (One found out later is a problem in the state, as at the start.)
const GIVEN_WITHIN: Duration = Duration::from_millis(500);

/// How often those are looked at meanwhile.
const LOOK_AGAIN: Duration = Duration::from_millis(10);

/// Whether `doc` is a setup: its `files` by name (one missing is none), those that hold a list
/// a list. (Any other JSON was taken for a setup with nothing in it, and emptied the
/// switcher.)
fn is_setup(doc: &Value) -> bool {
    const LISTS: [&str; 5] = [
        SOURCES_FILE,
        GLOBALS_FILE,
        SCENES_FILE,
        MIXES_FILE,
        TIMERS_FILE,
    ];
    doc["files"].as_object().is_some_and(|files| {
        LISTS
            .iter()
            .all(|f| files.get(*f).is_none_or(Value::is_array))
    })
}

/// What of a setup isn't here as it was saved ([`Service::setup_load`]'s answer): each
/// `{part, name, error, waiting}`.
#[derive(Debug, Default)]
pub(super) struct Missing(Vec<Value>);

impl Missing {
    fn add(&mut self, part: &str, name: &str, error: &str, waiting: bool) {
        self.0
            .push(json!({"part": part, "name": name, "error": error, "waiting": waiting}));
    }

    /// `part`'s `name` isn't here, for `error`, and won't be by itself.
    pub(super) fn gone(&mut self, part: &str, name: &str, error: &str) {
        self.add(part, name, error, false);
    }

    /// As [`gone`](Self::gone), but it is kept as saved, and comes once it can.
    pub(super) fn waits(&mut self, part: &str, name: &str, error: &str) {
        self.add(part, name, error, true);
    }
}

/// A setting kept for each input in a file of its own ([`Service::keep_by_input`]).
pub(super) struct KeptSetting {
    file: &'static str,
    /// Its field in the state.
    field: &'static str,
    /// The field as it is kept.
    pick: fn(&Value) -> Value,
    apply: Apply,
    /// (Taken before the store's lock, never while that is held.)
    now: Mutex<KeptNow>,
}

/// A [`KeptSetting`] as it is.
#[derive(Default)]
struct KeptNow {
    /// The file, by the inputs' uids.
    saved: serde_json::Map<String, Value>,
    /// The last save failed: tried again at the next look.
    unsaved: bool,
    /// The inputs looked at already: any other is new.
    seen: std::collections::BTreeSet<u32>,
    /// The count of setups loaded ([`Service::setup_gen`]) these are of.
    loaded: u64,
}

/// An input as the state to keep has it.
struct KeptInput {
    id: u32,
    uid: String,
    label: String,
    state: Value,
}

/// The inputs of `st`, the state to keep ([`Switcher::state_to_keep`]).
fn kept_inputs(st: &Value) -> Vec<KeptInput> {
    st["inputs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| {
            Some(KeptInput {
                id: u32::try_from(i["id"].as_u64()?).ok()?,
                uid: uid_in(i)?.to_owned(),
                label: i["label"].as_str().unwrap_or("").to_owned(),
                state: i.clone(),
            })
        })
        .collect()
}

/// An input's `field` when it has none: what a saved one is cleared with.
fn without(field: &str) -> Value {
    match field {
        "filters" => json!([]),
        "delay" => json!(0),
        "keep_active" => json!(false),
        "fields" => json!({}),
        _ => Value::Null,
    }
}

/// Whether an input has the setting `field`, `v` in its state (kept as `pick` has it):
/// not null, an empty list, a zero delay, a setting as every input has it, or false.
fn has_setting(field: &str, pick: fn(&Value) -> Value, v: &Value) -> bool {
    !v.is_null()
        && !(matches!(field, "delay" | "fields") && pick(v).is_null())
        && v.as_array().is_none_or(|a| !a.is_empty())
        && v.as_u64() != Some(0)
        && v.as_bool() != Some(false)
}

/// A setting kept for each input, by its field in the state, in words.
pub(super) fn setting_name(field: &str) -> &str {
    match field {
        "camera" => "camera control",
        "keep_active" => "keep-active setting",
        "on_air_snapshot" => "desk snapshot",
        "fields" => "setting for interlaced pictures",
        f => f,
    }
}

impl Service {
    /// Loads setup `name` (§S.28): the inputs it has and the switcher has the same stay as
    /// they are (cameras keep their connection); the rest go, its own come; its scenes,
    /// mixes, timers, filters, cameras' control, sound offsets and show replace these, then
    /// its program's transition and stingers (a setup without these: left as they are).
    /// Undo starts again. Answers what isn't here as the setup has it ([`Missing`]'s).
    pub(super) fn setup_load(&self, name: &str) -> Result<Vec<Value>, String> {
        let mut missing = Missing::default();
        // (A damaged one is set aside, and the answer says so.)
        let read =
            idn_common::fsutil::load_saved(&self.store.path(&Self::setup_file(name)?), |b| {
                serde_json::from_slice::<Value>(b).ok().filter(is_setup)
            });
        if !matches!(read, Ok(Some(_))) {
            // (Set aside, or removed by hand: no longer among the setups.)
            self.store.forget(SETUPS_DIR);
        }
        let doc: Value = read
            .map_err(|e| format!("setup {name:?}: {e}"))?
            .ok_or(format!("no setup {name:?}"))?;
        self.store.make_way()?;
        let files = &doc["files"];
        let settings = |file: &str, offsets: &serde_json::Map<String, Value>| match file {
            AUDIO_OFFSETS_FILE => offsets.clone(),
            _ => files[file].as_object().cloned().unwrap_or_default(),
        };
        let list = |file: &str| files[file].as_array().cloned().unwrap_or_default();
        let target = list(SOURCES_FILE);
        // (One setup at a time, and no saved input tried again meanwhile.)
        let _restoring = self.restoring.lock_ok();
        // (Nor does a change of an input from before, waiting for its files, come after.)
        self.changes.forget_all();
        // The inputs' sound offsets: the setup's; without them they stay as they are
        // (taken before its inputs go).
        let offsets = match files[AUDIO_OFFSETS_FILE].as_object() {
            Some(m) => m.clone(),
            None => self.audio_offsets_now(),
        };
        // The mixes go (made again from the setup).
        for (id, _) in self.sw.mix_names() {
            let _ = self.command_inner("remove_mix", &json!({"mix": id}));
        }
        // The inputs: those the setup has as they are stay, the others go.
        let left = self.keep_inputs_alike(target);
        let shots: Vec<Value> = left
            .iter()
            .filter(|x| x["ptz"].is_object() || x["virtual"].is_object())
            .cloned()
            .collect();
        {
            // (One save, up to the count: a setting's thread writes none of these over with
            // what it had of the last setup.)
            let saving = self.store.saving();
            // (Ended before all of them are written: the next start says so.)
            saving.keep_bytes(SETUP_LOADING, name.trim().as_bytes());
            // Its files, then what is made from them.
            for f in SETUP_FILES {
                let v = match files.get(*f) {
                    _ if *f == AUDIO_OFFSETS_FILE => Value::Object(offsets.clone()),
                    // (By name in it: one that isn't is none. A list written here for a
                    // setup without one was set aside as damaged.)
                    v if *f == MULTIVIEW_FILE || SETTING_FILES.contains(f) => v
                        .filter(|v| v.is_object())
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                    Some(v) => v.clone(),
                    None => json!([]),
                };
                if *f != SHOW_FILE || !v.is_array() {
                    saving.keep(f, &v);
                }
            }
            // The last setup's leftovers go (shots waiting for their camera, scenes' layers
            // whose input wasn't here): this one's own take their place, as at the start.
            // (Its inputs still to be made went with the others; one this setup has too
            // waits on.)
            self.unplaced_items.lock_ok().clear();
            // What is kept for each input read again now, before they come (each new one
            // then takes its own as at start). (The count moves with the shots' list held:
            // the shots' thread puts back what it took only if it hasn't.)
            let mut shots = self.pending_shots.lock_ok();
            shots.clear();
            let of = SETTING_FILES.iter().map(|f| (*f, settings(f, &offsets)));
            let mut loaded = self.loaded_settings.lock_ok();
            let before = self
                .setup_gen
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            *loaded = (before + 1, of.collect());
        }
        for n in self.sw.timer_names() {
            let _ = self.sw.timer(&n, TimerAction::Remove);
        }
        self.restore_timers(list(TIMERS_FILE), &mut missing);
        self.restore_inputs("setup's", left, &mut missing);
        // (From the setup, not from its files just written: a command that saves the scenes
        // as they are meanwhile, or the mixes' thread, may have written over those.)
        self.restore_globals(list(GLOBALS_FILE), &mut missing);
        self.restore_scenes(list(SCENES_FILE), &mut missing);
        self.restore_mixes(list(MIXES_FILE), &mut missing);
        self.restore_multiview(&files[MULTIVIEW_FILE], false, &mut missing);
        // The offsets at once (not a moment after, by the thread that keeps them), then the
        // program's transition and the stingers it keeps (a setup without them: left as
        // they are).
        self.apply_audio_offsets(&offsets);
        let notes = self.apply_live(&doc);
        if !notes.is_empty() {
            let said: Vec<&str> = notes.iter().map(|(why, _)| why.as_str()).collect();
            idn_open_protocol::log::log(&format!("switcher: setup {name}: {}", said.join("; ")));
        }
        for (why, waiting) in &notes {
            missing.add("program", "", why, *waiting);
        }
        let (show, notes) = crate::show::Show::from_saved(&files[SHOW_FILE]);
        if !notes.is_empty() {
            idn_open_protocol::log::log(&format!(
                "switcher: setup {name}: its show without what this build can't read: {}",
                notes.join("; ")
            ));
        }
        if files[SHOW_FILE].is_object() {
            for why in &notes {
                missing.gone("show", &show.name, why);
            }
        }
        // (Its file written again, with the show held: a cue fired meanwhile wrote the old
        // show over it. As the setup has it, with what this build can't read; a setup
        // without one: the empty show.)
        {
            let mut r = self.show.lock_ok();
            match files.get(SHOW_FILE).filter(|v| v.is_object()) {
                Some(v) => self.store.keep(SHOW_FILE, v),
                None => self.store.keep(SHOW_FILE, &show.to_json()),
            };
            *r = crate::show::Runner::new(show);
        }
        self.show_errors.lock_ok().clear();
        *self.undo.lock_ok() = UndoLog::default();
        // (What was saved half loaded goes.)
        self.save_sources();
        self.save_globals();
        self.save_scenes();
        self.show_changed();
        self.store
            .saving()
            .keep_bytes(SETUP_CURRENT, name.trim().as_bytes());
        self.loaded_whole();
        self.wait_settings_given();
        self.still_missing(&shots, &mut missing);
        Ok(missing.0)
    }

    /// The files here are of one setup again: the mark of one being loaded goes, and what was
    /// said of one half loaded.
    fn loaded_whole(&self) {
        if let Err(e) = self.store.remove(SETUP_LOADING)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            idn_open_protocol::log::log(&format!("switcher: {SETUP_LOADING}: {e}"));
        }
        *self.half_loaded.lock_ok() = None;
    }

    /// Whether the switcher ended in the middle of loading a setup: said, and a problem
    /// until a setup is loaded or saved. (The mark goes at once: this start says it.)
    pub(super) fn find_half_loaded(&self) -> bool {
        let Ok(name) = std::fs::read_to_string(self.store.path(SETUP_LOADING)) else {
            return false;
        };
        self.loaded_whole();
        idn_open_protocol::log::log(&format!(
            "switcher: it ended while setup {name:?} was loaded: what is here is part of that one and part of the one before"
        ));
        *self.half_loaded.lock_ok() = Some(name);
        true
    }

    /// What of the setup just loaded waits still, or never came: its inputs in their places,
    /// its `shots` (preset inputs, virtual shots), and its inputs' settings.
    fn still_missing(&self, shots: &[Value], missing: &mut Missing) {
        let waiting = self.unrestored.lock_ok().clone();
        for u in waiting {
            let label = hide_in_text(&self.label_of(u.id), &u.saved);
            missing.waits("input", &label, &u.error);
        }
        // (The list first: one leaves it only once it is made.)
        let pending = self.pending_shots.lock_ok().clone();
        let here = |uid: &Value| uid.as_str().and_then(|u| self.sw.input_by_uid(u));
        for x in shots {
            // (One without a uid got a new one: not to be told.)
            if !x["uid"].is_string() || here(&x["uid"]).is_some() {
                continue;
            }
            let of = [&x["ptz"]["camera"], &x["virtual"]["input"]];
            let label = x["label"].as_str().unwrap_or("Shot");
            if of.iter().all(|uid| here(uid).is_none()) {
                missing.waits("input", label, "its camera isn't here");
            } else if !pending.contains(x) {
                missing.gone("input", label, "it couldn't be made (the log says why)");
            }
        }
        let settings: Vec<(&str, u32, String)> = self
            .unapplied
            .lock_ok()
            .iter()
            .map(|((field, id), u)| (*field, *id, u.error.clone()))
            .collect();
        for (field, id, error) in settings {
            let why = format!("its saved {} can't be given: {error}", setting_name(field));
            missing.waits("setting", &self.label_of(id), &why);
        }
    }

    /// The inputs here that `target` (a setup's saved inputs) has just alike stay (a
    /// camera keeps its connection), the others go: what is left of `target` to make.
    fn keep_inputs_alike(&self, target: Vec<Value>) -> Vec<Value> {
        let mut left = target;
        let mut others = Vec::new();
        let st = self.sw.state_to_keep();
        for i in st["inputs"].as_array().into_iter().flatten() {
            let alike = self
                .saved_input(&st, i)
                .and_then(|b| left.iter().position(|t| *t == b));
            match alike {
                Some(k) => {
                    left.remove(k);
                }
                None => others.push(i["id"].clone()),
            }
        }
        for id in others {
            // One added apart from the setup's (another uid), else the same: it is the
            // setup's from now on. (The state read again each time: a shot names its
            // camera by the uid the camera may just have been given.)
            let st = self.sw.state_to_keep();
            let same = st["inputs"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|i| i["id"] == id)
                .and_then(|i| self.saved_input(&st, i))
                .map(|b| made_from(&b))
                .and_then(|b| left.iter().position(|t| made_from(t) == b))
                .filter(|&k| {
                    let n = id.as_u64().map_or(0, |n| n as u32);
                    uid_in(&left[k]).is_none_or(|uid| self.sw.take_uid(n, uid, None))
                });
            match same {
                Some(k) => {
                    left.remove(k);
                }
                None => {
                    let _ = self.command_inner("remove_input", &json!({"id": id}));
                }
            }
        }
        left
    }

    /// Makes an input again from how it is kept (`sources.json`, §S.28), under the uid it
    /// had: its id (`None`: a shot waiting for its camera). An error quotes none of its
    /// secrets.
    pub(super) fn restore_input(&self, x: &Value) -> Result<Option<u32>, String> {
        let ready = self.media.files.make_ready(x, &|| false);
        let ready = ready.map_err(|e| hide_in_text(&e, x))?;
        self.restore_ready(x, ready)
    }

    /// [`restore_input`](Self::restore_input), `ready` being what `x` is made from: no
    /// address, nor the site's library, is waited for.
    pub(super) fn restore_ready(&self, x: &Value, ready: Ready) -> Result<Option<u32>, String> {
        self.make_saved_input(x, ready)
            .map_err(|e| hide_in_text(&e, x))
    }

    fn make_saved_input(&self, x: &Value, ready: Ready) -> Result<Option<u32>, String> {
        let label = x["label"].as_str().unwrap_or("Title");
        let uid = uid_in(x).map_or_else(new_uid, str::to_owned);
        match ready {
            Ready::AsSaved => {}
            #[cfg(feature = "ffmpeg")]
            Ready::File(file) => {
                let r = self.add_saved_file(x, file)?;
                return Ok(r["id"].as_u64().map(|i| i as u32));
            }
            #[cfg(feature = "ffmpeg")]
            Ready::List(made, items) => {
                let (addr, made, player) = self.media.play_list(&x["list"], made, items)?;
                let id = self
                    .sw
                    .add_input_as(label, Source::Network(addr), &uid)
                    .map_err(|e| e.to_string())?;
                self.media.lists.lock_ok().insert(id, (made, player));
                return Ok(Some(id));
            }
            Ready::Slideshow(show) => {
                let id = self
                    .sw
                    .add_input_as(label, Source::Slideshow(show), &uid)
                    .map_err(|e| e.to_string())?;
                return Ok(Some(id));
            }
            Ready::Title(title, pictures) => {
                // (First: one that can't be drawn yet leaves the place held for it as it is.)
                self.sw.check_title(&title, &pictures)?;
                let id = self
                    .sw
                    .add_input_as(label, Source::Title, &uid)
                    .map_err(|e| e.to_string())?;
                if let Err(e) = self.sw.set_title_with(id, *title, pictures) {
                    // (Not left here empty, to be saved in its place.)
                    let _ = self.sw.remove_input(id);
                    return Err(e);
                }
                return Ok(Some(id));
            }
        }
        // Files, pictures, colours and network sources: as `add_input` adds them.
        if x["file"].is_string() || x["colour"].is_string() || x["network"].is_string() {
            let r = self.add_saved_input(x)?;
            return Ok(r["id"].as_u64().map(|i| i as u32));
        }
        if let Some(url) = x["stream"].as_str() {
            let (addr, ingest) =
                self.media
                    .open_stream(url, label, &x["channels"], &x["downmix"])?;
            let id = self
                .sw
                .add_input_as(label, Source::Network(addr), &uid)
                .map_err(|e| e.to_string())?;
            self.sw.set_downmix(id, ingest.downmix().clone());
            self.media
                .streams_in
                .lock_ok()
                .insert(id, (url.to_owned(), ingest));
            return Ok(Some(id));
        }
        if x["ptz"].is_object() || x["virtual"].is_object() {
            if !self.make_shot(x) {
                self.pending_shots.lock_ok().push(x.clone());
            }
            return Ok(None);
        }
        Err("not an input the setup keeps".into())
    }

    /// Keeps a setting of each input in the state directory (`file`), by the input's uid:
    /// its `field` in the state (as `pick` keeps it), given back with `apply` to that input
    /// when it appears (at start, or brought back by an undo): checked at each change. An
    /// input without one (null, an empty list, a zero) isn't kept. One that can't be given
    /// back stays in the file as it was saved ([`Service::give_back`]).
    pub(super) fn keep_by_input(
        self: &Arc<Self>,
        file: &'static str,
        field: &'static str,
        pick: fn(&Value) -> Value,
        apply: Apply,
    ) -> std::io::Result<Arc<KeptSetting>> {
        let kept = Arc::new(KeptSetting {
            file,
            field,
            pick,
            apply,
            now: Mutex::new(KeptNow {
                // (One that can't be read or parsed: set aside and said, not saved over
                // with nothing.)
                saved: self.store.load(file).unwrap_or_default(),
                ..Default::default()
            }),
        });
        let k = kept.clone();
        let what = format!("the saving of inputs' {}", setting_name(field));
        let mut version = 0;
        self.keep_thread(
            &format!("{field}-save"),
            field,
            &what,
            move |service, rounds| {
                while let Some(api) = service.upgrade() {
                    api.settle(&k, &mut k.now.lock_ok(), true);
                    rounds.done();
                    // (Waited without the service held: dropped by its host, it goes then,
                    // not up to 5 s later on this thread.)
                    drop(api);
                    let Some(v) = wait_change_weak(service, version, Duration::from_secs(5)) else {
                        return;
                    };
                    version = v;
                }
            },
        )?;
        Ok(kept)
    }

    /// The setting kept in `file` as the setup loaded last (the one counted `loaded`) has it:
    /// from the setup itself the first time, else from the file.
    fn setting_loaded(&self, file: &str, loaded: u64) -> serde_json::Map<String, Value> {
        let of_setup = {
            let mut all = self.loaded_settings.lock_ok();
            (all.0 == loaded).then(|| all.1.remove(file)).flatten()
        };
        of_setup.unwrap_or_else(|| self.store.load(file).unwrap_or_default())
    }

    /// Brings `k`'s file and the inputs together: what an input has is kept, and one new here
    /// gets what it had. Without `give` nothing is given back (that may wait for a file at an
    /// address): only what the inputs have now is saved.
    fn settle(&self, k: &KeptSetting, now: &mut KeptNow, give: bool) {
        let KeptSetting {
            file,
            field,
            pick,
            apply,
            ..
        } = *k;
        let count = || self.setup_gen.load(std::sync::atomic::Ordering::Relaxed);
        // A setup loaded (§S.28): its file read again, and given to every input; what an
        // input has and the setup doesn't is cleared. (A camera's control stayed on an input
        // both setups have, and was then kept as the new one's.)
        let gen_now = count();
        if gen_now != now.loaded {
            if !give {
                return;
            }
            now.loaded = gen_now;
            now.saved = self.setting_loaded(file, gen_now);
            // (Its file couldn't be written: it is, once it can be.)
            now.unsaved = self.store.why_unsaved(file).is_some();
            now.seen.clear();
            self.unapplied.lock_ok().retain(|(f, _), _| *f != field);
            for i in kept_inputs(&self.sw.state_to_keep()) {
                now.seen.insert(i.id);
                let x = match now.saved.get(&i.uid) {
                    Some(x) => x.clone(),
                    // (Only then: a desk snapshot can't be cleared but on a scene.)
                    None if has_setting(field, pick, &i.state[field]) => without(field),
                    None => continue,
                };
                if !self.give_back(field, &i, &x, apply, false) {
                    // (What it had from before isn't this setup's.)
                    let _ = apply(&self.sw, i.id, &without(field));
                }
            }
        }
        let before = now.saved.clone();
        let here = kept_inputs(&self.sw.state_to_keep());
        self.unapplied
            .lock_ok()
            .retain(|(f, id), _| *f != field || here.iter().any(|i| i.id == *id));
        for i in here {
            let v = &i.state[field];
            let has = has_setting(field, pick, v);
            if !give && !has && !now.seen.contains(&i.id) {
                // (New here: the thread gives it what it had.)
                continue;
            }
            let new = now.seen.insert(i.id);
            let key = (field, i.id);
            let tried = self.unapplied.lock_ok().get(&key).map(|u| u.tried);
            if has {
                now.saved.insert(i.uid.clone(), pick(v));
                // (Set since: the saved one is no longer waited for.)
                if tried.is_some() && self.unapplied.lock_ok().remove(&key).is_some() {
                    self.show_changed();
                }
            } else if new {
                // New here: what it had.
                if let Some(x) = now.saved.get(&i.uid) {
                    self.give_back(field, &i, x, apply, false);
                }
            } else if let Some(at) = tried {
                // Not given back yet: kept as saved, tried again now and then.
                if give
                    && at.elapsed() >= TRY_AGAIN
                    && let Some(x) = now.saved.get(&i.uid)
                {
                    self.give_back(field, &i, x, apply, true);
                }
            } else {
                now.saved.remove(&i.uid);
            }
        }
        now.unsaved |= now.saved != before;
        if now.unsaved {
            let saving = self.store.saving();
            // Not over a setup loaded meanwhile (its files are written with this held).
            if count() == now.loaded {
                now.unsaved = !saving.keep(file, &Value::Object(now.saved.clone()));
            }
        }
    }

    /// The settings `saved` in `file`, which couldn't be read at the start: those of inputs
    /// that have none now are given to them by the setting's thread, as to any new input. The
    /// uids of the inputs whose own, set since, stays.
    pub(super) fn take_settings(
        &self,
        file: &str,
        mut saved: serde_json::Map<String, Value>,
    ) -> Vec<String> {
        let mut all = self.kept_settings.get().into_iter().flatten();
        let Some(k) = all.find(|k| k.file == file) else {
            return Vec::new();
        };
        let mut now = k.now.lock_ok();
        // (As they are at this moment, first.)
        self.settle(k, &mut now, false);
        let mut kept = Vec::new();
        for (uid, x) in &now.saved {
            let was = saved.insert(uid.clone(), x.clone());
            if was.is_some_and(|w| w != *x) {
                kept.push(uid.clone());
            }
        }
        for i in kept_inputs(&self.sw.state_to_keep()) {
            if saved.contains_key(&i.uid) && !now.saved.contains_key(&i.uid) {
                now.seen.remove(&i.id);
            }
        }
        now.saved = saved;
        now.unsaved = true;
        kept
    }

    /// What the inputs' settings are now is in their files, not a moment later. (One whose
    /// thread is busy for long, a file at an address being opened, is left to it: those
    /// settings are answered, in words.)
    pub(super) fn flush_settings(&self) -> Vec<&'static str> {
        let mut left = Vec::new();
        let until = Instant::now() + FLUSH_WITHIN;
        for k in self.kept_settings.get().into_iter().flatten() {
            loop {
                if let Some(mut now) = k.now.try_lock_ok() {
                    self.settle(k, &mut now, false);
                    break;
                }
                if Instant::now() >= until {
                    idn_open_protocol::log::log(&format!(
                        "switcher: the inputs' {}: saved as they last were, not as they are now",
                        setting_name(k.field)
                    ));
                    left.push(setting_name(k.field));
                    break;
                }
                std::thread::sleep(LOOK_AGAIN);
            }
        }
        left
    }

    /// Waits until every input here was given its settings of the setup just loaded,
    /// [`GIVEN_WITHIN`] at most.
    fn wait_settings_given(&self) {
        let until = Instant::now() + GIVEN_WITHIN;
        let loaded = self.setup_gen.load(std::sync::atomic::Ordering::Relaxed);
        for k in self.kept_settings.get().into_iter().flatten() {
            loop {
                let given = k.now.try_lock_ok().is_some_and(|now| {
                    now.loaded == loaded
                        && kept_inputs(&self.sw.state_to_keep())
                            .iter()
                            .all(|i| now.seen.contains(&i.id))
                });
                if given {
                    break;
                }
                if Instant::now() >= until {
                    return;
                }
                std::thread::sleep(LOOK_AGAIN);
            }
        }
    }

    /// Gives input `i` its saved `field`, `x` (`again`: one that couldn't be given before):
    /// whether it could be. When not (a LUT or mask file that can't be read now), it is
    /// noted: kept in its file, tried again, a problem in the state meanwhile.
    fn give_back(
        &self,
        field: &'static str,
        i: &KeptInput,
        x: &Value,
        apply: Apply,
        again: bool,
    ) -> bool {
        let _one = self.applying.lock_ok();
        let key = (field, i.id);
        let was = self.unapplied.lock_ok().get(&key).map(|u| u.error.clone());
        if again && was.is_none() {
            // Set or cleared by a command since: that stands.
            return true;
        }
        let name = setting_name(field);
        match apply(&self.sw, i.id, x) {
            Ok(()) => {
                if was.is_some() {
                    self.unapplied.lock_ok().remove(&key);
                    self.show_changed();
                    idn_open_protocol::log::log(&format!(
                        "switcher: {}: its saved {name} given back",
                        i.label
                    ));
                }
                true
            }
            Err(e) => {
                let error = hide_in_text(&e, x);
                let said = was.as_ref() == Some(&error);
                if !said {
                    idn_open_protocol::log::log(&format!(
                        "switcher: {}: its saved {name} can't be given back: {error} (kept as saved, tried again)",
                        i.label
                    ));
                }
                let tried = Instant::now();
                self.unapplied
                    .lock_ok()
                    .insert(key, Unapplied { error, tried });
                if !said {
                    self.show_changed();
                }
                false
            }
        }
    }

    /// The way back from `cmd` with `v`, as things are now (§S.28).
    pub(super) fn inverse(&self, cmd: &str, v: &Value) -> Option<Step> {
        let st = self.sw.state_to_keep();
        // The input as the command takes it, by id or by label (a label
        // gave no step back, and undo undid an older edit).
        let call = super::commands::Call {
            name: cmd,
            v,
            sw: &self.sw,
            uid: None,
        };
        let id = call.id("id").ok().map(u64::from);
        let input = || {
            st["inputs"]
                .as_array()?
                .iter()
                .find(|i| i["id"].as_u64() == id)
                .cloned()
        };
        let step = |what: String, cmd: &str, body: Value| {
            Some(Step {
                what,
                cmd: cmd.into(),
                body,
            })
        };
        match cmd {
            "title" => {
                let i = input()?;
                let mut body = i["source"]["title"].clone();
                body["id"] = json!(id?);
                step(format!("the title {}", i["label"].as_str()?), "title", body)
            }
            "scene_items" => {
                let i = input()?;
                step(
                    format!("the scene {}", i["label"].as_str()?),
                    "scene_items",
                    json!({"id": id?, "items": i["source"]["scene"]["items"]}),
                )
            }
            // A global layer changed: its definition as it was; a new one: removed (§S.5).
            "global_layer" => {
                let want = v["layer"]["id"].as_u64()?;
                let old = st["global_layers"]
                    .as_array()?
                    .iter()
                    .find(|g| g["id"].as_u64() == Some(want))?
                    .clone();
                step(
                    format!("the global layer {}", old["name"].as_str().unwrap_or("")),
                    "global_layer",
                    json!({"layer": old}),
                )
            }
            "global_layer_remove" => {
                let want = v["id"].as_u64()?;
                let old = st["global_layers"]
                    .as_array()?
                    .iter()
                    .find(|g| g["id"].as_u64() == Some(want))?
                    .clone();
                // Every scene's copy of it, with its place there: they go with it.
                let mut copies = Vec::new();
                for i in st["inputs"].as_array().into_iter().flatten() {
                    let items = i["source"]["scene"]["items"].as_array();
                    for (at, item) in items.into_iter().flatten().enumerate() {
                        if item["global"].as_u64() == Some(want) {
                            copies.push(json!({"scene": i["id"], "at": at, "item": item}));
                        }
                    }
                }
                step(
                    format!(
                        "removing the global layer {}",
                        old["name"].as_str().unwrap_or("")
                    ),
                    "restore_global_layer",
                    json!({"layer": old, "copies": copies}),
                )
            }
            "filters" => {
                let i = input()?;
                let old = if i["filters"].is_array() {
                    i["filters"].clone()
                } else {
                    json!([])
                };
                step(
                    format!("the filters of {}", i["label"].as_str()?),
                    "filters",
                    json!({"id": id?, "filters": old}),
                )
            }
            "rename_input" => {
                let i = input()?;
                step(
                    format!("renaming {}", i["label"].as_str()?),
                    "rename_input",
                    json!({"id": id?, "label": i["label"]}),
                )
            }
            "show_set" => step(
                "the show's edit".into(),
                "show_set",
                json!({"show": self.show.lock_ok().show.to_json()}),
            ),
            // A cue's edit: the cue edit that puts it back (the places followed both ways,
            // as a whole show set back would not: the next cue moved, a follow time fired).
            "cue_add" | "cue_update" | "cue_delete" | "cue_move" => {
                let r = self.show.lock_ok();
                let len = r.show.cues.len();
                if cmd == "cue_add" {
                    let at = v["at"].as_u64().map_or(len + 1, |a| a as usize);
                    return step(format!("adding cue {at}"), "cue_delete", json!({"n": at}));
                }
                let n = v["n"].as_u64().filter(|&n| n >= 1).map(|n| n as usize)?;
                let cue = r.show.cues.get(n - 1)?;
                match cmd {
                    "cue_update" => step(
                        format!("changing cue {n} ({})", cue.name),
                        "cue_update",
                        json!({"n": n, "cue": cue.to_json()}),
                    ),
                    "cue_delete" => step(
                        format!("deleting cue {n} ({})", cue.name),
                        "cue_add",
                        json!({"at": n, "cue": cue.to_json()}),
                    ),
                    _ => {
                        let to = v["to"].as_u64()?;
                        step(
                            format!("moving cue {n} ({})", cue.name),
                            "cue_move",
                            json!({"n": to, "to": n}),
                        )
                    }
                }
            }
            "remove_input" => {
                let i = input()?;
                let label = i["label"].as_str()?.to_owned();
                // (Its delays back with it, at once.)
                let offset = &i["delay"];
                if i["source"]["scene"].is_object() {
                    step(
                        format!("removing {label}"),
                        "restore_scene",
                        json!({"old_id": id?, "uid": i["uid"], "label": label, "items": i["source"]["scene"]["items"],
                            "delay": offset}),
                    )
                } else {
                    let body = self.saved_input(&st, &i)?;
                    step(
                        format!("removing {label}"),
                        "restore_input",
                        json!({"old_id": id?, "input": body, "delay": offset,
                            "waiting": i["source"]["waiting"].is_string()}),
                    )
                }
            }
            _ => None,
        }
    }

    /// A setup's file from its name (letters, digits, spaces and `-_.()`; 60 at most), as
    /// the store names it.
    pub(super) fn setup_file(name: &str) -> Result<String, String> {
        let n = name.trim();
        if n.is_empty()
            || n.chars().count() > 60
            || n.starts_with('.')
            || !n
                .chars()
                .all(|c| c.is_alphanumeric() || " -_.()".contains(c))
        {
            return Err("a setup's name: letters, digits, spaces and - _ . ( ), 60 at most".into());
        }
        Ok(format!("{SETUPS_DIR}/{n}.json"))
    }

    /// Adds starter `name` (§S.32): its inputs (an input of the same label here is kept),
    /// its timers, and its show if this one has no cues. Nothing here is taken away.
    pub(super) fn starter(&self, name: &str) -> Result<Value, String> {
        let all: Value = serde_json::from_str(STARTERS).map_err(|e| e.to_string())?;
        let s = all
            .as_array()
            .and_then(|a| a.iter().find(|x| x["name"] == name))
            .ok_or(format!("no starter {name:?}"))?;
        let have: Vec<String> = self.sw.input_names().into_iter().map(|i| i.label).collect();
        let (mut added, mut kept) = (Vec::new(), Vec::new());
        for i in s["inputs"].as_array().into_iter().flatten() {
            let label = i["label"].as_str().unwrap_or("").to_owned();
            if have.contains(&label) {
                kept.push(label);
                continue;
            }
            self.command_inner("add_input", i)?;
            added.push(label);
        }
        for t in s["timers"].as_array().into_iter().flatten() {
            self.command_inner("timer", t)?;
        }
        let empty = self.show.lock_ok().show.to_json()["cues"]
            .as_array()
            .is_none_or(|c| c.is_empty());
        if empty {
            // Its cues put its titles on program: each in a scene of its own (§S.3).
            let mut show = s["show"].clone();
            for a in show["cues"]
                .as_array_mut()
                .into_iter()
                .flatten()
                .flat_map(|c| c["actions"].as_array_mut().into_iter().flatten())
            {
                if a["do"] == "switcher"
                    && let Some(cmd) = a["command"].as_str().map(str::to_owned)
                {
                    self.bus_body_in_scene(&cmd, &mut a["body"]);
                }
            }
            self.command_inner("show_set", &json!({"show": show}))?;
            self.forget_show_steps();
        }
        self.show_version
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(json!({"added": added, "kept": kept, "show": if empty { "set" } else { "kept" }}))
    }

    /// The setups saved, by name (a list), for the state.
    pub(super) fn setups(&self) -> Arc<Value> {
        self.store.shown(SETUPS_DIR, |store| {
            let mut v: Vec<String> = std::fs::read_dir(store.path(SETUPS_DIR))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    e.file_name()
                        .to_str()?
                        .strip_suffix(".json")
                        .map(str::to_owned)
                })
                .collect();
            v.sort();
            json!(v)
        })
    }

    /// The name of the setup saved or loaded last (null: none), for the state.
    pub(super) fn setup_current(&self) -> Arc<Value> {
        self.store.shown(SETUP_CURRENT, |store| {
            let name = std::fs::read_to_string(store.path(SETUP_CURRENT)).ok();
            json!(name.map(|n| n.trim().to_owned()))
        })
    }

    /// Saves the setup as it is now under `name` (§S.28): its files, and the program's
    /// transition and stingers ([`saved_live`](Self::saved_live)). One of the files there but
    /// not readable: an error, and no setup written. (It was left out, and loading the setup
    /// emptied that part.)
    pub(super) fn setup_save(&self, name: &str) -> Result<(), String> {
        let file = Self::setup_file(name)?;
        // (Nor what is here of files that couldn't be read: it isn't the setup.)
        SETUP_FILES.iter().try_for_each(|f| self.store.known(f))?;
        // (Not of a setup half loaded.)
        let _restoring = self.restoring.lock_ok();
        self.save_sources();
        self.save_globals();
        self.save_scenes();
        self.save_mixes();
        self.save_multiview();
        self.save_timers();
        {
            let r = self.show.lock_ok();
            self.store.write(SHOW_FILE, &r.show.to_json())?;
        }
        // (Their threads write them a moment after a change.)
        let left = self.flush_settings();
        if !left.is_empty() {
            return Err(format!(
                "the inputs' settings are being changed ({}): save the setup again in a moment",
                left.join(", ")
            ));
        }
        // (One not saved is as it was before: the setup would have that, and be answered as
        // saved.)
        self.save_unsaved();
        for f in SETUP_FILES {
            if let Some(e) = self.store.why_unsaved(f) {
                return Err(format!("saving the setup: {f} couldn't be saved: {e}"));
            }
        }
        let mut files = serde_json::Map::new();
        for f in SETUP_FILES {
            let read = match std::fs::read(self.store.path(f)) {
                Ok(b) => serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => Err(e.to_string()),
            };
            let v = read.map_err(|e| format!("saving the setup: reading {f}: {e}"))?;
            files.insert((*f).to_owned(), v);
        }
        // The offsets as they are now (always, none too: loading it sets them).
        files.insert(
            AUDIO_OFFSETS_FILE.to_owned(),
            Value::Object(self.audio_offsets_now()),
        );
        let mut doc = json!({"name": name.trim(), "files": files});
        for (k, v) in self.saved_live() {
            doc[k] = v;
        }
        // (This account's only, as the files it is made of: its inputs' addresses whole.)
        let saving = self.store.saving();
        saving
            .write_bytes(&file, doc.to_string().as_bytes())
            .map_err(|e| format!("saving the setup: {e}"))?;
        // (The setup is saved: its name not kept as the current one is a problem of its own,
        // as at a load, not the answer.)
        saving.keep_bytes(SETUP_CURRENT, name.trim().as_bytes());
        // (What is here is a setup now, however it came to be.)
        *self.half_loaded.lock_ok() = None;
        Ok(())
    }

    /// The inputs' delays by uid (`audio-offsets.json`) as they are now: the file's
    /// (inputs not here keep theirs), with every input here as it is (none: left out).
    pub(super) fn audio_offsets_now(&self) -> serde_json::Map<String, Value> {
        let mut m = self
            .store
            .value(AUDIO_OFFSETS_FILE)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        for i in kept_inputs(&self.sw.state_to_keep()) {
            match saved_delay(&i.state["delay"]) {
                Value::Null => m.remove(&i.uid),
                d => m.insert(i.uid, d),
            };
        }
        m
    }

    /// Gives every input here its delays from `offsets` by uid (none: 0).
    fn apply_audio_offsets(&self, offsets: &serde_json::Map<String, Value>) {
        for i in kept_inputs(&self.sw.state_to_keep()) {
            let want = delays_from(offsets.get(&i.uid).unwrap_or(&Value::Null));
            if delays_from(&i.state["delay"]) != want {
                let _ = self.sw.input_delays(i.id, want.0, want.1);
            }
        }
    }

    /// What a setup keeps of the program besides its files (§S.28): [`live_of`] now.
    fn saved_live(&self) -> serde_json::Map<String, Value> {
        live_of(&self.sw.state_to_keep())
    }

    /// Gives a stinger back as kept, its clip the input `input`.
    pub(super) fn give_stinger(&self, n: usize, input: u32, s: &Value) -> Result<(), String> {
        let num = |v: &Value, d: f32| v.as_f64().map_or(d, |x| x as f32);
        self.sw.stinger(
            n,
            Some(crate::Stinger {
                input,
                duration: num(&s["duration"], 1.0),
                cut: num(&s["cut"], 0.5),
            }),
        )
    }

    /// Gives the program's transition back as kept: `false` if a mix took its place (a
    /// luma wipe's pattern isn't here).
    pub(super) fn give_transition(&self, t: &Value) -> Result<bool, String> {
        let by_uid = |u: &Value| -> Option<u64> {
            u.as_str()
                .and_then(|u| self.sw.input_by_uid(u))
                .map(u64::from)
        };
        let kind = transition_kind(t, &by_uid);
        let whole = t["kind"] != "luma" || matches!(kind, Kind::Luma { .. });
        let duration = t["duration"].as_f64().map_or(1.0, |x| x as f32);
        self.sw.transition(kind, duration).map(|()| whole)
    }

    /// Applies what [`live_of`] kept, each part only if `doc` (a setup, `program.json`) has
    /// it: what couldn't be (an input not here: that stinger empty, a luma wipe a mix, kept
    /// as saved until it can be: `true` with why).
    pub(super) fn apply_live(&self, doc: &Value) -> Vec<(String, bool)> {
        let mut notes = Vec::new();
        for (k, s) in doc["stingers"].as_array().into_iter().flatten().enumerate() {
            let n = k + 1;
            let given = if s.is_object() {
                s["input"]
                    .as_str()
                    .and_then(|u| self.sw.input_by_uid(u))
                    .ok_or_else(|| "its input isn't here".to_owned())
                    .and_then(|input| self.give_stinger(n, input, s))
            } else {
                self.sw.stinger(n, None)
            };
            if let Err(e) = &given {
                let _ = self.sw.stinger(n, None);
                notes.push((format!("stinger {n}: {e}"), true));
            }
            self.part_placed(Part::Stinger(n), s, given.is_ok() || !s.is_object());
        }
        let t = &doc["transition"];
        if t.is_object() {
            let given = self.give_transition(t);
            match &given {
                Ok(true) => {}
                Ok(false) => {
                    let why = "the transition: its luma pattern isn't here, a mix";
                    notes.push((why.to_owned(), true));
                }
                Err(e) => notes.push((format!("the transition: {e}"), false)),
            }
            self.part_placed(Part::Transition, t, given != Ok(false));
        }
        notes
    }

    /// Forgets the show's undo steps (its cues' edits, its edits as a whole), back and
    /// forward, as the show they were taken on is replaced as a whole: a new one, one
    /// loaded or imported, a starter's. Undo then neither edits another show's cues by
    /// their places nor puts the old show back; the setup's other steps stay.
    pub(super) fn forget_show_steps(&self) {
        let of_show = |s: &Step| s.cmd == "show_set" || s.cmd.starts_with("cue_");
        let mut log = self.undo.lock_ok();
        log.back.retain(|s| !of_show(s));
        log.forward.retain(|s| !of_show(s));
    }

    /// Undoes (or redoes) the last edit of the setup: what it was.
    pub(super) fn undo_redo(&self, undo: bool) -> Result<Value, String> {
        let step = {
            let mut log = self.undo.lock_ok();
            let list = if undo {
                &mut log.back
            } else {
                &mut log.forward
            };
            list.pop().ok_or(if undo {
                "nothing to undo"
            } else {
                "nothing to redo"
            })?
        };
        // Its input as it is now (made again by an undo since), and so the inputs its
        // layers show.
        let mut body = step.body.clone();
        remap_step(&step.cmd, &mut body, &self.undo.lock_ok().ids);
        let counter = if step.cmd.starts_with("restore_") {
            None
        } else {
            self.inverse(&step.cmd, &body)
        };
        let r = self.run_step(&step.cmd, &body);
        let back = |list: &mut Vec<Step>, s: Step| list.push(s);
        match r {
            Ok(out) => {
                let counter = counter.or_else(|| {
                    // Made by this step: removed again. (A global layer's id is no
                    // input's: the input with its number was removed.)
                    let cmd = made_away(&step.cmd);
                    out["id"].as_u64().map(|id| Step {
                        what: step.what.clone(),
                        cmd: cmd.into(),
                        body: json!({"id": id}),
                    })
                });
                let made = (step.body["old_id"].as_u64(), out["id"].as_u64());
                if let (Some(old), Some(new)) = made {
                    // What showed it shows it again: scenes' layers, global layers,
                    // stingers, luma wipes (left naming its old id when it went).
                    match self.sw.remap_input(old as u32, new as u32) {
                        Ok(()) => {
                            self.save_globals();
                            self.save_scenes();
                            self.save_mixes();
                        }
                        Err(e) => idn_open_protocol::log::log(&format!(
                            "switcher: {} made again, not put back where it was: {e}",
                            step.what
                        )),
                    }
                }
                let mut log = self.undo.lock_ok();
                if let (Some(old), Some(new)) = made {
                    log.ids.insert(old, new);
                }
                if let Some(mut c) = counter {
                    c.what = step.what.clone();
                    if undo {
                        back(&mut log.forward, c)
                    } else {
                        back(&mut log.back, c)
                    }
                }
                drop(log);
                self.show_changed();
                Ok(json!({"done": step.what}))
            }
            Err(e) => {
                // Kept to be tried again (a port another program holds, a file moved):
                // it was lost for good.
                let what = format!("{}: {e}", step.what);
                let mut log = self.undo.lock_ok();
                if undo {
                    back(&mut log.back, step)
                } else {
                    back(&mut log.forward, step)
                }
                Err(what)
            }
        }
    }

    /// Runs an undo step: a command, or an input made again.
    pub(super) fn run_step(&self, cmd: &str, body: &Value) -> Result<Value, String> {
        match cmd {
            "restore_input" => {
                // (One still to be made waits again, as it did; one this side listens for
                // waits for its next sender, not the undo.)
                let listens = MediaFiles::listens(&body["input"]);
                let id = if body["waiting"] == true || listens {
                    let why = if listens {
                        WAITS_FOR_SENDER
                    } else {
                        NOT_ANSWERED
                    };
                    // (Not while one is added: a try from before it was removed, just then
                    // adding it, took this place for its own, and it went for good.)
                    let id = {
                        let _restoring = self.restoring.lock_ok();
                        self.hold_place(body["input"].clone(), why.to_owned())
                    };
                    self.ask_retry();
                    id
                } else {
                    self.restore_input(&body["input"])?
                };
                self.save_sources();
                if let Some(id) = id {
                    let (picture, sound) = delays_from(&body["delay"]);
                    // (It is here: an error now would have it made again at the next undo.)
                    let _ = self.sw.input_delays(id, picture, sound);
                }
                Ok(json!({"id": id}))
            }
            // (The scene's layers as they were: one may be of an input removed since.)
            "scene_items" => {
                let id = body["id"]
                    .as_u64()
                    .and_then(|i| u32::try_from(i).ok())
                    .ok_or("id: a scene's")?;
                let items = crate::scene::items_from_json(&body["items"])?;
                self.sw.scene_items_back(id, items)?;
                self.save_scenes();
                Ok(json!({}))
            }
            "restore_scene" => {
                let uid = uid_in(body).map_or_else(new_uid, str::to_owned);
                let label = body["label"].as_str().unwrap_or("Scene");
                let items = crate::scene::items_from_json(&body["items"])?;
                let id = self
                    .sw
                    .add_input_as(label, Source::Scene, &uid)
                    .map_err(|e| e.to_string())?;
                if let Err(e) = self.sw.scene_items_back(id, items) {
                    // (Not left empty: each try of the undo would add another.)
                    let _ = self.sw.remove_input(id);
                    return Err(e);
                }
                self.save_scenes();
                let (picture, sound) = delays_from(&body["delay"]);
                let _ = self.sw.input_delays(id, picture, sound);
                Ok(json!({"id": id}))
            }
            // A global layer removed, back with its copies where they were in the scenes.
            "restore_global_layer" => {
                let out =
                    self.run_command("global_layer", &json!({"layer": body["layer"]}), false)?;
                let layer = out["id"].as_u64();
                for c in body["copies"].as_array().into_iter().flatten() {
                    let scene = c["scene"].as_u64().and_then(|i| u32::try_from(i).ok());
                    // (A scene removed since, or one with a copy again: nothing to put back.)
                    let Some((id, mut items)) = scene.and_then(|id| Some((id, self.sw.scene(id)?)))
                    else {
                        continue;
                    };
                    if items.iter().any(|i| i.global.map(u64::from) == layer) {
                        continue;
                    }
                    let at = c["at"].as_u64().map_or(items.len(), |a| a as usize);
                    let put = crate::scene::Item::from_json(&c["item"]).and_then(|item| {
                        items.insert(at.min(items.len()), item);
                        self.sw.scene_items_back(id, items)
                    });
                    if let Err(e) = put {
                        idn_open_protocol::log::log(&format!(
                            "switcher: a global layer is back, not in scene {id}: {e}"
                        ));
                    }
                }
                self.save_scenes();
                Ok(out)
            }
            _ => self.run_command(cmd, body, false),
        }
    }
}

/// The command that takes away again what the undo step `cmd` made, by the id it answers.
fn made_away(cmd: &str) -> &'static str {
    match cmd {
        "global_layer" | "restore_global_layer" => "global_layer_remove",
        _ => "remove_input",
    }
}

/// Points an undo step's body at the inputs made again since (`ids`: old id → new): its
/// `id` (not a global layer's), its layers' sources (`scene_items`, a scene made again), a
/// global layer's and those of its copies, and the scenes they are in.
fn remap_step(cmd: &str, body: &mut Value, ids: &std::collections::BTreeMap<u64, u64>) {
    let now = |mut id: u64| {
        while let Some(&n) = ids.get(&id) {
            id = n;
        }
        id
    };
    if let Some(id) = body["id"].as_u64()
        && cmd != "global_layer_remove"
    {
        body["id"] = json!(now(id));
    }
    let fix = |it: &mut Value| {
        if let Some(src) = it.get("source").and_then(Value::as_u64) {
            it["source"] = json!(now(src));
        }
    };
    if let Some(items) = body.get_mut("items").and_then(Value::as_array_mut) {
        for it in items {
            fix(it);
        }
    }
    if let Some(layer) = body.get_mut("layer").filter(|l| l.is_object()) {
        fix(layer);
    }
    for c in body
        .get_mut("copies")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(scene) = c["scene"].as_u64() {
            c["scene"] = json!(now(scene));
        }
        if let Some(item) = c.get_mut("item").filter(|i| i.is_object()) {
            fix(item);
        }
    }
}

/// The uid of the input `id` in `st`, the state to keep; null for none.
pub(super) fn uid_of(st: &Value, id: &Value) -> Value {
    st["inputs"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| !id.is_null() && i["id"] == *id)
        .map_or(Value::Null, |i| i["uid"].clone())
}

/// The program's `transition` and the 8 `stingers` (null: empty) as a setup and
/// `program.json` keep them, inputs by uid, from `st`, the state to keep. (The global
/// layers are a file of the setup, §S.5.)
pub(super) fn live_of(st: &Value) -> serde_json::Map<String, Value> {
    let uid = |id: &Value| uid_of(st, id);
    let stingers: Vec<Value> = st["stingers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| match uid(&s["input"]) {
            Value::Null => Value::Null,
            u => json!({"input": u, "duration": s["duration"], "cut": s["cut"]}),
        })
        .collect();
    let mut m = serde_json::Map::new();
    m.insert(
        "transition".into(),
        saved_transition(&st["transition"], &uid),
    );
    m.insert("stingers".into(), Value::Array(stingers));
    m
}

/// A transition as a setup and `mixes.json` keep it (§S.28), from the state's: `kind`,
/// `duration`, a wipe's `soft` edge, a luma wipe's `luma` {`pattern` (its input's uid),
/// `soft`, `invert`}.
pub(super) fn saved_transition(t: &Value, uid: &dyn Fn(&Value) -> Value) -> Value {
    let mut out = json!({"kind": t["kind"], "duration": t["duration"]});
    if t["soft"].is_number() {
        out["soft"] = t["soft"].clone();
    }
    if t["luma"].is_object() {
        out["luma"] = json!({"pattern": uid(&t["luma"]["pattern"]), "soft": t["luma"]["soft"],
            "invert": t["luma"]["invert"]});
    }
    out
}

/// A kept transition's kind ([`saved_transition`]'s, or `mixes.json`'s before it had a
/// soft edge or luma: the wipe's default edge, a mix): a luma wipe's pattern found by uid;
/// one whose pattern isn't here, a mix.
pub(super) fn transition_kind(t: &Value, by_uid: &dyn Fn(&Value) -> Option<u64>) -> Kind {
    let soft = |v: &Value| v.as_f64().map_or(0.05, |x| x as f32);
    match t["kind"].as_str().unwrap_or("mix") {
        "luma" => by_uid(&t["luma"]["pattern"]).map_or(Kind::Mix, |p| Kind::Luma {
            pattern: p as u32,
            soft: soft(&t["luma"]["soft"]).clamp(0.0, 1.0),
            invert: t["luma"]["invert"].as_bool().unwrap_or(false),
        }),
        name => Kind::parse(name, soft(&t["soft"])).unwrap_or(Kind::Mix),
    }
}

/// An input's picture delay and sound delay from a saved value or the state's `delay`:
/// `{picture_ms, sound_ms}`, or a number alone (as kept before 2026-12-11: a sound
/// delay); anything else: none.
pub(super) fn delays_from(v: &Value) -> (u32, i32) {
    let (picture, sound) = match v.as_i64() {
        Some(ms) => (0, ms),
        None => (
            v["picture_ms"].as_i64().unwrap_or(0),
            v["sound_ms"].as_i64().unwrap_or(0),
        ),
    };
    (
        picture.clamp(0, 2000) as u32,
        sound.clamp(-500, 2000) as i32,
    )
}

/// An input's setting for interlaced pictures from a saved value or the state's `fields`
/// (`{deinterlace, order}`); what it doesn't say: `auto`.
pub(super) fn fields_from(v: &Value) -> crate::Fields {
    let name = |k: &str| v[k].as_str().unwrap_or("auto");
    crate::Fields {
        deinterlace: crate::Deinterlace::from_name(name("deinterlace")).unwrap_or_default(),
        order: crate::FieldOrder::from_name(name("order")).unwrap_or_default(),
    }
}

/// That setting as kept: `{deinterlace, order}`, null when both are `auto`.
pub(super) fn saved_fields(v: &Value) -> Value {
    let f = fields_from(v);
    if f == crate::Fields::default() {
        return Value::Null;
    }
    json!({"deinterlace": f.deinterlace.name(), "order": f.order.name()})
}

/// An input's delays as kept: `{picture_ms, sound_ms}`, null when both are 0.
pub(super) fn saved_delay(v: &Value) -> Value {
    match delays_from(v) {
        (0, 0) => Value::Null,
        (picture_ms, sound_ms) => json!({"picture_ms": picture_ms, "sound_ms": sound_ms}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A setup is not saved while a setting's thread holds the inputs' settings: they would be
    /// in it as they last were.
    #[test]
    fn a_setup_is_not_saved_with_settings_as_they_were() {
        let dir = idn_common::testing::TempDir::new("switcher-setup-busy");
        let svc = crate::service::tests::small_service(&dir);
        let save = || svc.command("setup_save", &json!({"name": "Now"}));
        let kept = svc.kept_settings.get().unwrap()[0].clone();
        {
            let _busy = kept.now.lock_ok();
            let e = save().unwrap_err();
            assert!(e.contains(setting_name(kept.field)), "{e}");
            assert!(!dir.join(SETUPS_DIR).join("Now.json").exists());
        }
        save().unwrap();
        svc.close(Duration::from_secs(1));
    }
}
