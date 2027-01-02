//! The files of the saved setup that couldn't be read as the switcher started (a share not
//! mounted yet, a disk's passing error): tried again at growing waits
//! ([`SwitcherConfig::state_retry`]) and taken once all of them can be read, without a
//! restart. What was made or set meanwhile stays, and what is saved comes in beside it; where
//! both have the same thing, the one here stays, the event `state_unread` names it, and a
//! copy of the file is kept beside it. What is on air is left as it is.

use super::kept_program::PROGRAM_FILE;
use super::lifecycle::{keep_copy, show_from};
use super::setups::Missing;
use super::*;
use idn_common::backoff::Backoff;
use std::collections::{BTreeMap, BTreeSet};

/// How often it is looked whether a file waits, or the folder's disk came.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// How many of the things that stay the event names (the count is always whole).
const NAMED: usize = 20;

/// What stayed as it is here, against what is saved: each with its file.
type Kept = Vec<(&'static str, String)>;

impl Service {
    /// Keeps trying the files that couldn't be read at the start, the waits between two tries
    /// from `waits.0` up to `waits.1`.
    pub(super) fn keep_unread_tried(
        self: &Arc<Self>,
        waits: (Duration, Duration),
    ) -> std::io::Result<()> {
        // (The program as the start left it: what differs later was set.)
        let base = self.program_to_keep();
        let mut waits = Backoff::new(waits.0, waits.1);
        let mut next: Option<Instant> = None;
        let mut told = BTreeSet::new();
        self.keep_thread(
            "idn-switcher-unread",
            "unread",
            "the retry of the switcher's files that couldn't be read",
            move |service, rounds| {
                loop {
                    let Some(api) = service.upgrade().filter(|api| !api.is_closing()) else {
                        return;
                    };
                    api.store.note_late_disk();
                    let waiting = api.store.to_take();
                    api.tell_waiting(&waiting, &mut told);
                    let due = next.is_some_and(|t| Instant::now() >= t);
                    if waiting.is_empty() {
                        next = None;
                        waits.reset();
                    } else if due || next.is_none() {
                        // (Set first: a panic in this try doesn't bring the next one on. One
                        // new here was just tried by the start.)
                        next = Some(Instant::now() + waits.next());
                    }
                    let card = api.monitor_card.lock_ok().is_some();
                    if due && !waiting.is_empty() && api.take_late(&base) {
                        told.clear();
                        // (A card tried since the start has its thread.)
                        if !card && let Err(e) = api.keep_monitor_card() {
                            idn_open_protocol::log::log(&format!(
                                "switcher: the monitor's saved sound card isn't tried again: {e}"
                            ));
                        }
                    }
                    rounds.done();
                    drop(api);
                    std::thread::sleep(LOOK_EVERY);
                }
            },
        )
    }

    /// Says by an event which files are waited for, each once.
    fn tell_waiting(&self, waiting: &[(String, String)], told: &mut BTreeSet<String>) {
        let new: Vec<_> = waiting.iter().filter(|w| !told.contains(&w.0)).collect();
        let Some((_, why)) = new.first() else {
            return;
        };
        let files: Vec<&str> = new.iter().map(|w| w.0.as_str()).collect();
        let text = format!("{} couldn't be read: {why}", files.join(", "));
        let fields = json!({"files": files, "error": why});
        self.events.emit("state_unread", "warning", &text, fields);
        told.extend(waiting.iter().map(|w| w.0.clone()));
    }

    /// Reads the files that wait and takes what they hold, if all can be read now: whether it
    /// did. (Not in part: scenes without their inputs would come in half.)
    fn take_late(&self, base: &Value) -> bool {
        // (No setup loaded or saved, nor a saved input made, meanwhile.)
        let _restoring = self.restoring.lock_ok();
        if self.is_closing() || !self.store.on_its_disk() {
            return false;
        }
        let mut kept: Kept = Vec::new();
        let mut files: Vec<String> = Vec::new();
        // A setup loaded before the folder's disk came: that one stands, and the files it
        // takes the place of are copied aside.
        if self.setup_gen.load(std::sync::atomic::Ordering::Relaxed) != 0 {
            let waiting = self.store.to_take();
            let of_setup = SETUP_FILES
                .iter()
                .filter(|f| waiting.iter().any(|w| w.0 == **f));
            let of_setup: Vec<&'static str> = of_setup.copied().collect();
            if !of_setup.is_empty() {
                if self.store.make_way().is_err() {
                    return false;
                }
                files.extend(of_setup.iter().map(|f| (*f).to_owned()));
                let stays = |f| (f, "the setup loaded meanwhile".to_owned());
                kept.extend(of_setup.into_iter().map(stays));
            }
        }
        let waiting: Vec<String> = self.store.to_take().into_iter().map(|w| w.0).collect();
        let mut docs = BTreeMap::new();
        for name in &waiting {
            let Ok(doc) = self.read_late(name) else {
                return false;
            };
            // (None: removed meanwhile. What is here is saved in its place.)
            if let Some(doc) = doc {
                docs.insert(name.as_str(), doc);
            }
        }
        let gone = waiting.iter().filter(|n| !docs.contains_key(n.as_str()));
        let gone: Vec<String> = gone.cloned().collect();
        let missing = &mut Missing::default();
        self.take_inputs(&mut docs, missing, &mut kept);
        self.take_single(&mut docs, &mut kept);
        if let Some(doc) = docs.remove(PROGRAM_FILE) {
            let stays = self.take_program(base, doc);
            kept.extend(stays.into_iter().map(|part| (PROGRAM_FILE, part)));
        }
        for name in &waiting {
            // (What stays goes over what the file has of it.)
            if kept.iter().any(|(f, _)| f == name)
                && let Err(e) = keep_copy(&self.store.path(name))
                && e.kind() != std::io::ErrorKind::NotFound
            {
                let why = format!(
                    "it is taken, but for what was changed meanwhile, and no copy of the file \
                     could be made: {e}"
                );
                self.store.leave_alone(name, why);
            }
            self.store.is_taken(name);
        }
        // (The inputs' settings and the program's are saved by their threads.)
        for name in &waiting {
            self.save_file(name);
        }
        self.save_unsaved();
        self.show_changed();
        files.extend(waiting.into_iter().filter(|n| !gone.contains(n)));
        self.tell_taken(&files, &gone, &kept);
        true
    }

    /// `name` as saved, of the kind of value it holds (another is set aside as damaged).
    fn read_late(&self, name: &str) -> Result<Option<Value>, String> {
        const LISTS: &[&str] = &[
            SOURCES_FILE,
            GLOBALS_FILE,
            SCENES_FILE,
            MIXES_FILE,
            TIMERS_FILE,
            SCREENS_FILE,
        ];
        if LISTS.contains(&name) {
            let list = self.store.read::<Vec<Value>>(name)?;
            return Ok(list.map(Value::Array));
        }
        let object = self.store.read::<serde_json::Map<String, Value>>(name)?;
        Ok(object.map(Value::Object))
    }

    /// Takes what the setup is made of, in the order of a start: the inputs' settings, the
    /// timers, the inputs, the global layers, the scenes, the mixes, the multiview.
    fn take_inputs(
        &self,
        docs: &mut BTreeMap<&str, Value>,
        missing: &mut Missing,
        kept: &mut Kept,
    ) {
        let mut list = |file: &str| match docs.remove(file) {
            Some(Value::Array(list)) => Some(list),
            _ => None,
        };
        let (timers, sources) = (list(TIMERS_FILE), list(SOURCES_FILE));
        let (globals, scenes) = (list(GLOBALS_FILE), list(SCENES_FILE));
        let mixes = list(MIXES_FILE);
        for file in SETTING_FILES.iter().copied() {
            if let Some(Value::Object(saved)) = docs.remove(file) {
                let stays = self.take_settings(file, saved).into_iter();
                kept.extend(stays.map(|uid| (file, self.label_by_uid(&uid))));
            }
        }
        if let Some(mut timers) = timers {
            let st = self.sw.state();
            let here = names_of(&st["timers"]);
            timers.retain(|t| not_here(t, &here, TIMERS_FILE, kept));
            self.restore_timers(timers, missing);
        }
        let late_inputs = sources.is_some() || scenes.is_some();
        if let Some(mut sources) = sources {
            sources.retain(|x| self.uid_is_free(x));
            self.add_sources(sources, missing);
        }
        // (A saved global layer whose id another has now comes in under a new one, in the
        // saved scenes too.)
        let mut moved = BTreeMap::new();
        if let Some(mut globals) = globals {
            let here = self.sw.global_layers().into_iter().map(|g| u64::from(g.id));
            let ids: Vec<u64> = here.collect();
            moved = new_ids(&mut globals, &ids);
            self.add_globals(globals, missing);
        }
        if late_inputs {
            self.place_globals();
        }
        if let Some(mut scenes) = scenes {
            scenes.retain(|x| self.uid_is_free(x));
            for item in scenes.iter_mut().flat_map(layers_of) {
                if let Some(new) = item["global"].as_u64().and_then(|g| moved.get(&g)) {
                    item["global"] = json!(new);
                }
            }
            self.restore_scenes(scenes, missing);
        }
        if late_inputs {
            self.place_layers();
        }
        let late_mixes = mixes.is_some();
        if let Some(mut mixes) = mixes {
            let here: BTreeSet<String> = self.sw.mix_names().into_iter().map(|m| m.1).collect();
            mixes.retain(|m| not_here(m, &here, MIXES_FILE, kept));
            self.add_mixes(mixes, missing);
        } else if late_inputs && !self.store.touched(MIXES_FILE) {
            // (Read at the start, when what was on their buses wasn't here.)
            let here = self.sw.mix_names();
            for m in self.store.list(MIXES_FILE).unwrap_or_default() {
                let id = here.iter().find(|(_, name)| m["name"] == name.as_str());
                if let Some((id, _)) = id
                    && m["follow"] != true
                {
                    self.give_mix(*id, &m, missing);
                }
            }
        }
        let multiview = docs.remove(MULTIVIEW_FILE);
        if self.store.touched(MULTIVIEW_FILE) {
            kept.extend(multiview.map(|_| (MULTIVIEW_FILE, "all of it".to_owned())));
        } else {
            // (Read at the start, its tiles' inputs weren't here.)
            let again = || match late_inputs || late_mixes {
                true => self.store.value(MULTIVIEW_FILE),
                false => None,
            };
            if let Some(saved) = multiview.or_else(again) {
                self.restore_multiview(&saved, true, missing);
            }
        }
    }

    /// Takes the files that are one thing each: as saved, unless set meanwhile.
    fn take_single(&self, docs: &mut BTreeMap<&str, Value>, kept: &mut Kept) {
        for file in [
            MONITOR_FILE,
            CHROMA_FILE,
            MIXING_FILE,
            CLOCK_FILE,
            DELAY_MEMORY_FILE,
            NETWORK_FILE,
            RECORDINGS_FILE,
            SCREENS_FILE,
            SHOW_FILE,
        ] {
            let Some(doc) = docs.remove(file) else {
                continue;
            };
            if self.store.touched(file) {
                kept.push((file, "all of it".to_owned()));
                continue;
            }
            match file {
                MONITOR_FILE => self.give_monitor(&doc),
                CHROMA_FILE => self.give_chroma(&doc),
                MIXING_FILE => self.give_mixing(&doc),
                CLOCK_FILE => self.give_clock(&doc),
                DELAY_MEMORY_FILE => self.give_delay_memory(&doc),
                NETWORK_FILE => self.give_network(&doc),
                RECORDINGS_FILE => self.give_recordings(&doc),
                SCREENS_FILE => {
                    if let Some(list) = doc.as_array() {
                        self.give_screens(list);
                    }
                }
                _ => {
                    let show = show_from(&self.store, Some(doc));
                    *self.show.lock_ok() = crate::show::Runner::new(show);
                    self.show_errors.lock_ok().clear();
                    self.forget_show_steps();
                }
            }
        }
    }

    /// Whether no input or scene here has the uid of the saved `x`.
    fn uid_is_free(&self, x: &Value) -> bool {
        saved::uid_in(x).is_none_or(|uid| self.sw.input_by_uid(uid).is_none())
    }

    /// The label of the input `uid` (its uid when it isn't here).
    fn label_by_uid(&self, uid: &str) -> String {
        let id = self.sw.input_by_uid(uid);
        id.map_or_else(|| uid.to_owned(), |id| self.label_of(id))
    }

    /// Says that `files` are read now, and what stays as it was made or set meanwhile; and of
    /// `gone`, which aren't there any more, that what the switcher has is saved in their place.
    fn tell_taken(&self, files: &[String], gone: &[String], kept: &Kept) {
        let named = kept
            .iter()
            .take(NAMED)
            .map(|(f, what)| format!("{f}: {what}"));
        let named: Vec<String> = named.collect();
        let mut text = match files {
            [] => String::new(),
            files => format!(
                "{} can be read now: what is saved there is back",
                files.join(", ")
            ),
        };
        if !kept.is_empty() {
            let more = if kept.len() > NAMED { ", …" } else { "" };
            text = format!(
                "{text}, but for what was changed meanwhile: {}{more}",
                named.join(", ")
            );
        }
        if !gone.is_empty() {
            let and = if text.is_empty() { "" } else { "; " };
            text = format!(
                "{text}{and}{} isn't there any more: what the switcher has is saved in its place",
                gone.join(", ")
            );
        }
        idn_open_protocol::log::log(&format!("switcher: {text}"));
        let fields = json!({
            "files": files, "gone": gone, "over": true, "kept": named, "kept_count": kept.len(),
        });
        self.events.emit("state_unread", "ok", &text, fields);
    }
}

/// The `name`s in a list of the state.
fn names_of(list: &Value) -> BTreeSet<String> {
    let all = list.as_array().into_iter().flatten();
    all.filter_map(|x| x["name"].as_str().map(str::to_owned))
        .collect()
}

/// Whether the saved `x` of `file` has a name of its own; one whose name is among those
/// `here` is noted as staying.
fn not_here(x: &Value, here: &BTreeSet<String>, file: &'static str, kept: &mut Kept) -> bool {
    let name = x["name"].as_str().unwrap_or("");
    let free = !here.contains(name);
    if !free {
        kept.push((file, name.to_owned()));
    }
    free
}

/// The layers of a saved scene.
fn layers_of(scene: &mut Value) -> impl Iterator<Item = &mut Value> {
    let items = scene.get_mut("items").and_then(Value::as_array_mut);
    items.into_iter().flatten()
}

/// Gives the saved global layers `globals` whose id is among those `here` one that nobody
/// has: the new id by the old.
fn new_ids(globals: &mut [Value], here: &[u64]) -> BTreeMap<u64, u64> {
    let saved = globals.iter().filter_map(|g| g["id"].as_u64());
    let mut taken: BTreeSet<u64> = saved.chain(here.iter().copied()).collect();
    let mut moved = BTreeMap::new();
    for g in globals {
        let Some(id) = g["id"].as_u64().filter(|id| here.contains(id)) else {
            continue;
        };
        let new = (1..).find(|n| !taken.contains(n)).unwrap_or(id);
        taken.insert(new);
        moved.insert(id, new);
        g["id"] = json!(new);
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::super::tests::small_service;
    use super::*;

    /// A saved global layer comes in under an id nobody has, saved or here.
    #[test]
    fn a_global_layers_id_in_use_is_changed() {
        let mut globals = [json!({"id": 1}), json!({"id": 2}), json!({"id": 4})];
        let moved = new_ids(&mut globals, &[2, 3]);
        assert_eq!(moved, BTreeMap::from([(2, 5)]));
        assert_eq!(
            globals,
            [json!({"id": 1}), json!({"id": 5}), json!({"id": 4})]
        );
        assert!(new_ids(&mut globals, &[]).is_empty());
    }

    /// The saved setup that couldn't be read at the start is a problem and an event, and
    /// comes in once it can be, beside what was made meanwhile; then all is saved.
    #[test]
    fn a_setup_read_later_is_taken_without_a_restart() {
        let dir = idn_common::testing::TempDir::new("switcher-late-setup");
        let start = || small_service(&dir);
        let within = Duration::from_secs(30);
        let svc = start();
        let cmd = |svc: &Service, c: &str, v: Value| svc.command(c, &v).unwrap();
        let red = cmd(
            &svc,
            "add_input",
            json!({"label": "Red", "colour": "#ff0000"}),
        )["id"]
            .clone();
        let main = cmd(&svc, "add_input", json!({"label": "Main", "scene": true}))["id"].clone();
        let layer = json!({"id": 1, "source": red});
        cmd(&svc, "scene_items", json!({"id": main, "items": [layer]}));
        let filters = json!([{"type": "correct"}]);
        cmd(&svc, "filters", json!({"id": red, "filters": filters}));
        let up = |name: &str| json!({"name": name, "action": "set", "mode": "up"});
        cmd(&svc, "timer", up("Sermon"));
        assert!(svc.stop(Duration::from_secs(5)));

        let files = [SOURCES_FILE, SCENES_FILE, FILTERS_FILE, TIMERS_FILE];
        let aside = |f: &str| dir.join(format!("{f}.kept"));
        for f in files {
            std::fs::rename(dir.join(f), aside(f)).unwrap();
            std::fs::create_dir(dir.join(f)).unwrap();
        }
        let svc = start();
        cmd(
            &svc,
            "add_input",
            json!({"label": "Blue", "colour": "#0000ff"}),
        );
        let down = json!({"name": "Sermon", "action": "set", "mode": "down", "seconds": 60});
        cmd(&svc, "timer", down);
        let events = || {
            let all = svc.events.newest(100).into_iter();
            all.filter(|e| e["event"] == "state_unread")
                .collect::<Vec<Value>>()
        };
        let waits = || !svc.store.to_take().is_empty();
        assert!(idn_common::testing::wait_until(within, || events().len() == 1));
        assert!(waits() && dir.join(SOURCES_FILE).is_dir());
        // (Not in part.)
        for f in files.iter().skip(1) {
            std::fs::remove_dir(dir.join(f)).unwrap();
            std::fs::rename(aside(f), dir.join(f)).unwrap();
        }
        assert!(!svc.take_late(&Value::Null) && svc.sw.input_by_label("Main").is_none());
        std::fs::remove_dir(dir.join(SOURCES_FILE)).unwrap();
        std::fs::rename(aside(SOURCES_FILE), dir.join(SOURCES_FILE)).unwrap();

        assert!(idn_common::testing::wait_until(within, || events().len() == 2));
        assert!(!waits());
        let id = |label: &str| svc.sw.input_by_label(label).unwrap();
        assert!(id("Blue") != id("Red"));
        assert_eq!(svc.sw.scene(id("Main")).unwrap().len(), 1);
        // (The newest first.)
        let over = &events()[0];
        assert_eq!(over["over"], true, "{over}");
        assert_eq!(over["kept"], json!(["timers.json: Sermon"]), "{over}");
        let copies = |f: &str| idn_common::fsutil::set_aside_copies(&dir.join(f)).len();
        assert_eq!((copies(TIMERS_FILE), copies(SOURCES_FILE)), (1, 0));
        // The filters are given by their own thread.
        let has_filters = || {
            let st = svc.sw.state();
            let mut inputs = st["inputs"].as_array().unwrap().iter();
            inputs.any(|i| {
                i["label"] == "Red" && i["filters"].as_array().is_some_and(|f| f.len() == 1)
            })
        };
        assert!(idn_common::testing::wait_until(within, has_filters));
        assert!(svc.stop(Duration::from_secs(5)));
        let read = |f: &str| -> Value {
            serde_json::from_slice(&std::fs::read(dir.join(f)).unwrap()).unwrap()
        };
        assert_eq!(read(SOURCES_FILE).as_array().unwrap().len(), 2);
        assert_eq!(read(SCENES_FILE).as_array().unwrap().len(), 1);
        assert_eq!(read(FILTERS_FILE).as_object().unwrap().len(), 1);
        assert_eq!(read(TIMERS_FILE)[0]["mode"]["down"], 60.0);
    }
}
