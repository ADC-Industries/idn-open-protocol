//! What is kept of the program itself between runs (`program.json`): its transition, its
//! stingers, its sound and its captions' settings, given back at every start. What is on
//! air ([`on_air`]) comes back after a crash, or a restart the switcher makes itself (a new
//! format), and not after a deliberate stop: then the program starts black
//! ([`after_crash`]).

use super::after_crash::{
    Last, OFF, ON_AIR_FILE, TOO_LONG_AGO, TOO_OFTEN, more_than_mixes, offered_for, too_long_ago,
};
use super::*;
use crate::LastStage;
use crate::engine::{NET_SAFETY_PCT, NET_WAIT};
use std::collections::BTreeMap;

/// The program's transition, stingers, sound and captions' settings.
pub(super) const PROGRAM_FILE: &str = "program.json";
/// The settings are looked at no more often than this (the state changes with each frame
/// of a transition).
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// A part of `program.json` that can need something not here at the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Part {
    /// A luma wipe, whose pattern is an input.
    Transition,
    /// A stinger (from 1), whose clip is an input.
    Stinger(usize),
    /// The sound's source: an input, a card, the Node's routed sound.
    Sound,
}

#[derive(Default)]
pub(super) struct KeptProgram {
    /// The file as last written or read; held while it is written, so an older look never
    /// goes over a newer one.
    written: Mutex<Value>,
    /// The saved parts that couldn't be given back, as saved: kept in the file, given back
    /// once they can be, let go when something else is set in their place. (Taken before
    /// the engine's locks, never while one is held.)
    waiting: Mutex<BTreeMap<Part, Value>>,
}

/// Whether what `live` (as `program.json`) has for a part is what stands in for a waiting
/// one; anything else was set since.
fn stands_in(live: &Value, part: Part) -> bool {
    match part {
        Part::Transition => live["transition"]["kind"] == "mix",
        Part::Stinger(n) => live["stingers"][n - 1].is_null(),
        Part::Sound => live["audio"]["source"] == "program",
    }
}

/// What is on air in `st`, the state to keep: the scenes on program and preview, by uid,
/// whether it is faded to black, and the mixes' own buses, by the mixes' names. A transition
/// half done is as finished. `None`: nothing is on air. (The layers shown, the global ones
/// too, are the scenes': [`Service::save_shown_layers`].)
pub(super) fn on_air(st: &Value) -> Option<Value> {
    let buses = |of: &Value| {
        let (program, preview) = finished(of, &st["stingers"]);
        (setups::uid_of(st, program), setups::uid_of(st, preview))
    };
    let (program, preview) = buses(st);
    let mut mixes = serde_json::Map::new();
    // (One that follows the program has its buses.)
    let own = st["mixes"].as_array().into_iter().flatten();
    for m in own.filter(|m| m["follows_program"] != true) {
        let (program, preview) = buses(m);
        if let Some(name) = m["name"].as_str()
            && !(program.is_null() && preview.is_null())
        {
            let own = json!({"program": program, "preview": preview});
            mixes.insert(name.to_owned(), own);
        }
    }
    let ftb = st["ftb"]["on"] == true;
    let something = !program.is_null() || !preview.is_null() || ftb || !mixes.is_empty();
    something.then(|| json!({"program": program, "preview": preview, "ftb": ftb, "mixes": mixes}))
}

/// The program and preview of `of` (the state, or a mix of it) once its transition is
/// finished. A stinger past its cut point has swapped them already.
fn finished<'a>(of: &'a Value, stingers: &Value) -> (&'a Value, &'a Value) {
    let t = &of["transition"];
    let position = t["position"].as_f64().unwrap_or(0.0) as f32;
    let (program, preview) = (&of["program"], &of["preview"]);
    if t["running"] != true && position <= 0.0 {
        return (program, preview);
    }
    let past_cut = || {
        let n: usize = t["kind"].as_str()?.strip_prefix("stinger-")?.parse().ok()?;
        let s = &stingers[n.checked_sub(1)?];
        let (duration, cut) = (s["duration"].as_f64()? as f32, s["cut"].as_f64()? as f32);
        Some(position > 0.0 && position * duration >= cut)
    };
    match past_cut() {
        Some(true) => (program, preview),
        _ => (preview, program),
    }
}

/// Which layers of which scenes are shown, in `st`, the state to keep.
fn shown_layers(st: &Value) -> Vec<(Value, Value, Value)> {
    let inputs = st["inputs"].as_array().into_iter().flatten();
    let layers = inputs.flat_map(|i| {
        let items = i["source"]["scene"]["items"].as_array();
        items
            .into_iter()
            .flatten()
            .map(move |l| (i["uid"].clone(), l["id"].clone(), l["visible"].clone()))
    });
    layers.collect()
}

impl Service {
    /// Sets a part of the program by a command; the saved one still waiting for its place
    /// goes.
    pub(super) fn set_program_part(
        &self,
        part: Part,
        set: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let mut waiting = self.kept_program.waiting.lock_ok();
        set()?;
        waiting.remove(&part);
        Ok(())
    }

    /// `program.json` as it should be now: the program's settings, the waiting parts in
    /// their places.
    pub(super) fn program_to_keep(&self) -> Value {
        let mut waiting = self.kept_program.waiting.lock_ok();
        let st = self.sw.state_to_keep();
        let source = match &st["audio"]["source"] {
            s if s.get("input").is_some() => match setups::uid_of(&st, &s["input"]) {
                Value::Null => json!("program"),
                uid => json!({"input": uid}),
            },
            s => s.clone(),
        };
        let (audio, captions) = (&st["audio"], &st["captions"]);
        let mut live = Value::Object(setups::live_of(&st));
        live["audio"] = json!({
            "source": source, "gain_db": audio["gain_db"], "delay_ms": audio["delay_ms"],
            "denoise": audio["denoise"], "take_feed": audio["take_feed"],
        });
        // (Kept when set to something else than it starts with.)
        let last = self.sw.last_stage_set();
        if last != LastStage::default() {
            live["audio"]["last_stage"] = json!(last);
        }
        // (Only where one is set: as a file from before it reads.)
        let (mode, ms) = self.sw.net_wait();
        if (mode, ms) != NET_WAIT {
            live["audio"]["net_wait"] = json!(mode);
            live["audio"]["net_wait_ms"] = json!(ms);
        }
        let pct = self.sw.net_safety();
        if pct != NET_SAFETY_PCT {
            live["audio"]["net_safety_pct"] = json!(pct);
        }
        live["captions"] = json!({
            "on": captions["on"], "clear_after": captions["clear_after"], "from": captions["from"],
        });
        waiting.retain(|part, _| stands_in(&live, *part));
        for (part, saved) in waiting.iter() {
            let place = match part {
                Part::Transition => Some(&mut live["transition"]),
                Part::Stinger(n) => live["stingers"].get_mut(n - 1),
                Part::Sound => Some(&mut live["audio"]["source"]),
            };
            if let Some(place) = place {
                *place = saved.clone();
            }
        }
        live
    }

    /// Writes `program.json` if it isn't as it should be.
    pub(super) fn save_program(&self) {
        let mut written = self.kept_program.written.lock_ok();
        let now = self.program_to_keep();
        if *written != now && self.store.keep(PROGRAM_FILE, &now) {
            *written = now;
        }
    }

    /// Saves the scenes when a layer was shown or hidden since `seen`, by whatever did it: a
    /// trigger does so without a command, which saves them itself.
    fn save_shown_layers(&self, st: &Value, seen: &mut Option<Vec<(Value, Value, Value)>>) {
        let now = shown_layers(st);
        if seen.as_ref().is_some_and(|was| *was != now) {
            // (Not in the middle of a setup's load, which saves them when it is done: at the
            // next look.)
            let one = self.restoring.try_lock();
            if matches!(one, Err(std::sync::TryLockError::WouldBlock)) {
                return;
            }
            self.save_scenes();
        }
        *seen = Some(now);
    }

    /// Keeps what is on air up to date, at each change: a cut the moment before a crash is
    /// what comes back. On a thread of its own, woken by the engine, which waits for no disk.
    /// (Many changes, one write: a transition counts as finished from its first frame on.)
    pub(super) fn keep_on_air_saved(self: &Arc<Self>) -> std::io::Result<()> {
        let what = "the saving of what is on air";
        let mut version = 0;
        self.keep_thread(
            "idn-switcher-air",
            "on_air",
            what,
            move |service, rounds| {
                while let Some(api) = service.upgrade() {
                    api.save_on_air(&api.sw.on_air_to_keep());
                    let failed = api.store.why_unsaved(ON_AIR_FILE).is_some();
                    rounds.done();
                    drop(api);
                    // (A disk that takes nothing isn't asked again with every frame.)
                    if failed {
                        std::thread::sleep(LOOK_EVERY);
                    }
                    let Some(v) = wait_change_weak(service, version, Duration::from_secs(5)) else {
                        return;
                    };
                    version = v;
                }
            },
        )
    }

    /// Keeps `program.json` up to date as the state changes, and gives
    /// the waiting parts back once they can be (their input came, the Node is there). (And
    /// what runs: a stream or recording that failed by itself no longer does.)
    pub(super) fn keep_program_saved(self: &Arc<Self>) -> std::io::Result<()> {
        let what = "the saving of the switcher's program";
        let (mut version, mut layers) = (0, None);
        self.keep_thread("program-save", "program", what, move |service, rounds| {
            while let Some(api) = service.upgrade() {
                api.place_waiting();
                api.save_program();
                let st = api.sw.state_to_keep();
                api.save_shown_layers(&st, &mut layers);
                api.save_running();
                rounds.done();
                // (Waited without the service held, as the mixes' thread.)
                drop(api);
                std::thread::sleep(LOOK_EVERY);
                let Some(v) = wait_change_weak(service, version, Duration::from_secs(5)) else {
                    return;
                };
                version = v;
            }
        })
    }

    /// The saved parts that wait for their place, as problems (§S.37): what the program has
    /// instead isn't what was saved.
    pub(super) fn waiting_parts(&self) -> Vec<Value> {
        let waiting = self.kept_program.waiting.lock_ok().clone();
        let parts = waiting.iter().map(|(part, saved)| match part {
            Part::Transition => (
                json!({"part": "transition"}),
                "its luma wipe's pattern isn't here: a mix until it is".to_owned(),
            ),
            Part::Stinger(n) => (
                json!({"part": "stinger", "number": n}),
                format!("stinger {n}'s clip isn't here: none until it is"),
            ),
            Part::Sound if saved.get("card").is_some() => (
                json!({"part": "sound", "card": saved["card"]}),
                "its sound card couldn't be opened: the inputs' own sound goes out until the \
                 card is set again, or the switcher starts again"
                    .to_owned(),
            ),
            Part::Sound => (
                json!({"part": "sound"}),
                "its sound's source isn't here: the inputs' own sound goes out until it is"
                    .to_owned(),
            ),
        });
        parts
            .map(|(fields, why)| {
                idn_web::problems::problem(
                    "program_not_restored",
                    "warning",
                    &format!("the program as it was saved: {why}"),
                    fields,
                )
            })
            .collect()
    }

    /// Notes a part given back, or keeps it as `saved` until it can be.
    pub(super) fn part_placed(&self, part: Part, saved: &Value, placed: bool) {
        let mut waiting = self.kept_program.waiting.lock_ok();
        if placed {
            waiting.remove(&part);
        } else {
            waiting.insert(part, saved.clone());
        }
    }

    fn by_uid(&self, uid: &Value) -> Option<u32> {
        self.sw.input_by_uid(uid.as_str()?)
    }

    /// Tries the waiting parts again whose input is here now, or that need the Node. (Not a
    /// sound card: opening it is not tried over and over; the next start does.)
    pub(super) fn place_waiting(&self) {
        if self.kept_program.waiting.lock_ok().is_empty() {
            return;
        }
        // (Those something else was set over go first.)
        let _ = self.program_to_keep();
        let mut waiting = self.kept_program.waiting.lock_ok();
        waiting.retain(|part, saved| {
            let placed = match part {
                Part::Transition => self
                    .by_uid(&saved["luma"]["pattern"])
                    .is_some_and(|_| self.give_transition(saved).is_ok_and(|whole| whole)),
                Part::Stinger(n) => self
                    .by_uid(&saved["input"])
                    .is_some_and(|input| self.give_stinger(*n, input, saved).is_ok()),
                Part::Sound if saved.get("card").is_some() => false,
                Part::Sound => self.give_sound(saved).is_ok(),
            };
            !placed
        });
    }

    /// The saved sound's source, its gain and delay as they are.
    fn give_sound(&self, saved: &Value) -> Result<(), String> {
        let source = match saved {
            Value::String(s) if s == "none" => AudioSource::None,
            Value::String(s) if s == "routed" => AudioSource::Routed,
            s if s.get("input").is_some() => {
                AudioSource::Input(self.by_uid(&s["input"]).ok_or("its input isn't here")?)
            }
            s if s.get("card").is_some() => AudioSource::Card {
                device: s["card"].as_str().map(str::to_owned),
                first: s["first"]
                    .as_u64()
                    .and_then(|n| u16::try_from(n.max(1) - 1).ok())
                    .unwrap_or(0),
            },
            _ => AudioSource::FollowProgram,
        };
        let (gain_db, delay_ms) = self.sw.audio_trim();
        self.sw.audio(source, gain_db, delay_ms)
    }

    /// Gives the program's settings back at the start, once the inputs are there. What
    /// can't be (an input not here, a card that won't open, no Node yet) is said, and kept
    /// as it was saved.
    pub(super) fn restore_program(&self) {
        let Some(doc) = self.store.value(PROGRAM_FILE) else {
            return;
        };
        self.give_program(&doc);
        *self.kept_program.written.lock_ok() = doc;
    }

    /// The parts of `doc` (as `program.json`) given to the program, each only if `doc` has it.
    pub(super) fn give_program(&self, doc: &Value) {
        let mut notes: Vec<String> = self.apply_live(doc).into_iter().map(|n| n.0).collect();
        let audio = &doc["audio"];
        if audio.is_object() {
            let gain = audio["gain_db"].as_f64().unwrap_or(0.0) as f32;
            let delay = audio["delay_ms"].as_u64().unwrap_or(0).min(2000) as u32;
            let _ = self.sw.audio(AudioSource::FollowProgram, gain, delay);
            let given = self.give_sound(&audio["source"]);
            self.part_placed(Part::Sound, &audio["source"], given.is_ok());
            if let Err(e) = given {
                notes.push(format!("the program's sound: {e}"));
            }
            let _ = self
                .sw
                .audio_denoise(audio["denoise"].as_bool().unwrap_or(false));
            let _ = self
                .sw
                .take_feed(audio["take_feed"].as_bool().unwrap_or(false));
            let last = &audio["last_stage"];
            if !last.is_null() {
                let given = serde_json::from_value::<LastStage>(last.clone())
                    .map_err(|e| e.to_string())
                    .and_then(|l| self.sw.last_stage(l));
                if let Err(e) = given {
                    notes.push(format!("the program's last stage: {e}"));
                }
            }
            let mode = audio["net_wait"].as_str().unwrap_or(NET_WAIT.0);
            let ms = audio["net_wait_ms"]
                .as_u64()
                .map_or(NET_WAIT.1, |ms| u32::try_from(ms).unwrap_or(u32::MAX));
            if let Err(e) = self.sw.audio_net_wait(mode, ms) {
                notes.push(format!("the wait for the network: {e}"));
            }
            let pct = audio["net_safety_pct"]
                .as_u64()
                .map_or(NET_SAFETY_PCT, |pct| u32::try_from(pct).unwrap_or(u32::MAX));
            if let Err(e) = self.sw.audio_net_safety(pct) {
                notes.push(format!("the room on top of the sound's delay: {e}"));
            }
        }
        let captions = &doc["captions"];
        if captions.is_object() {
            self.sw
                .captions(captions["on"].as_bool(), captions["clear_after"].as_f64());
            self.sw
                .captions_from(captions["from"].as_str().map(str::to_owned));
        }
        if !notes.is_empty() {
            idn_open_protocol::log::log(&format!(
                "switcher: not given back yet, kept as saved: {}",
                notes.join("; ")
            ));
        }
    }

    /// `doc`, the saved `program.json` that couldn't be read at the start, given to the
    /// program but for the parts set since: those that aren't as in `base` (what
    /// [`program_to_keep`](Self::program_to_keep) was at the start). The parts that stay.
    pub(super) fn take_program(&self, base: &Value, doc: Value) -> Vec<String> {
        let now = self.program_to_keep();
        let (mut kept, mut given) = (Vec::new(), serde_json::Map::new());
        for (part, saved) in doc.as_object().into_iter().flatten() {
            if now[part.as_str()] == base[part.as_str()] {
                given.insert(part.clone(), saved.clone());
            } else if now[part.as_str()] != *saved {
                kept.push(part.clone());
            }
        }
        self.give_program(&Value::Object(given));
        kept
    }

    /// Puts back what was on air if the switcher restarted itself no longer than
    /// `restart_within` ago, or crashed no longer than `crash_within` ago (which is told, and
    /// not done with the setting `back_on_air` off); else the program stays black, and what
    /// was on air is offered to the host, as is what the last run offered already.
    pub(super) fn restore_on_air(&self, restart_within: Duration, crash_within: Duration) {
        let now = idn_common::epoch::secs();
        let air = &self.back.air;
        let last = air.take(&self.store, now, restart_within, crash_within);
        let again = self.offer_on_air_again(&air.offered(), now, offered_for(crash_within));
        let Some((was, at)) = air.left() else {
            return;
        };
        let on = self.streams.settings.lock_ok().back_on_air;
        // (With the program still offered, mixes alone are neither back on air nor lost: they
        // come back at every start.)
        let tells = !again || more_than_mixes(&was);
        let not_back = |level: &str, why: &str| {
            if !tells {
                return;
            }
            let text = format!("what was on air isn't put back: {why}");
            idn_open_protocol::log::log(&format!("switcher: {text}"));
            let fields = json!({ "error": why });
            self.events.emit("not_back_on_air", level, &text, fields);
        };
        match last {
            Last::Restart(was) => {
                let put = self.put_on_air(&was);
                self.tell_on_air(&was, &put, false);
            }
            Last::Crash(was) if on => {
                let put = self.put_on_air(&was);
                self.tell_on_air(&was, &put, tells);
            }
            Last::TooOften => {
                not_back(
                    "error",
                    "the switcher ended again soon after each of its last starts",
                );
                self.offer_on_air(was, at, if on { TOO_OFTEN } else { OFF });
            }
            Last::TooOld(ago) if on => {
                not_back("info", &too_long_ago(ago));
                self.offer_on_air(was, at, TOO_LONG_AGO);
            }
            Last::Crash(_) | Last::TooOld(_) | Last::Nothing => {
                self.offer_on_air(was, at, OFF);
            }
        }
    }

    /// Puts what `was` on air (as [`on_air`] has it) back: what can be, the rest said in the
    /// log and in what this answers.
    pub(super) fn put_on_air(&self, was: &Value) -> PutBack {
        let mut put = PutBack {
            ftb: was["ftb"] == true,
            ..PutBack::default()
        };
        // (Black first: what was faded out isn't seen for a moment.)
        if put.ftb {
            self.sw.black_at_once();
        }
        let mut one = |mix: Option<&str>, bus: &str, uid: &Value| {
            let done = self.find_bus(mix, uid.as_str()?).and_then(|(mix, id)| {
                match (mix, bus) {
                    (None, "program") => self.sw.program(id),
                    (None, _) => self.sw.preview(id),
                    (Some(mix), "program") => self.sw.mix_program(mix, id),
                    (Some(mix), _) => self.sw.mix_preview(mix, id),
                }?;
                Ok((mix, id))
            });
            match done {
                Ok(done) => Some(done),
                Err(e) => {
                    let lost = Lost::new(mix, bus, e);
                    idn_open_protocol::log::log(&format!(
                        "switcher: not put back on air as it was: {lost}"
                    ));
                    put.missing.push(lost);
                    None
                }
            }
        };
        let program = one(None, "program", &was["program"]);
        let preview = one(None, "preview", &was["preview"]);
        // (The mixes are here, with their buses as saved: before a transition half done.)
        let mut mixes = Vec::new();
        for (name, own) in was["mixes"].as_object().into_iter().flatten() {
            let name = Some(name.as_str());
            let on = one(name, "program", &own["program"]);
            one(name, "preview", &own["preview"]);
            mixes.extend(on.and_then(|(mix, _)| mix));
        }
        put.program = program.map(|(_, id)| id);
        put.preview = preview.map(|(_, id)| id);
        put.mixes = mixes;
        put
    }

    /// The mix `name` (`None`: the program's own buses) and the input `uid`, by their numbers
    /// in this run; or which of the two isn't here.
    pub(super) fn find_bus(
        &self,
        name: Option<&str>,
        uid: &str,
    ) -> Result<(Option<u32>, u32), String> {
        let mix = match name {
            None => None,
            Some(name) => {
                let mixes = self.sw.mix_names();
                let mix = mixes.into_iter().find(|(_, n)| n == name);
                Some(mix.ok_or("the mix isn't here any more")?.0)
            }
        };
        let id = self.sw.input_by_uid(uid);
        Ok((mix, id.ok_or("its input isn't here any more")?))
    }

    /// Says what of what `was` on air is `put` back, by one event: `back_on_air`, or
    /// `not_back_on_air` when the program was on and is empty now, or nothing is back. When
    /// all of it is back only with `always` (after a crash, or when the host asked for it).
    pub(super) fn tell_on_air(&self, was: &Value, put: &PutBack, always: bool) {
        let empty = was["program"].is_string() && put.program.is_none();
        let nothing =
            !put.ftb && put.program.is_none() && put.preview.is_none() && put.mixes.is_empty();
        if put.missing.is_empty() && (nothing || !always) {
            return;
        }
        let label = put.program.map(|id| self.label_of(id));
        let mut fields = put.to_json(label.as_deref());
        let (event, level, mut text) = if empty || nothing {
            // (The program's comes first.)
            let error = put.missing.first().map(|l| l.error.clone());
            fields["error"] = json!(error);
            let text = match empty {
                true => "the program is empty after a restart",
                false => "what was on air isn't back after a restart",
            };
            let level = if empty { "error" } else { "warning" };
            ("not_back_on_air", level, text.to_owned())
        } else {
            let mut text = "back on air after a restart".to_owned();
            if let Some(label) = &label {
                text += &format!(": {label} on program");
            }
            ("back_on_air", "warning", text)
        };
        if put.ftb {
            text += ", faded to black";
        }
        if !put.missing.is_empty() {
            let lost: Vec<String> = put.missing.iter().map(Lost::to_string).collect();
            text += &format!("; not put back: {}", lost.join(", "));
        }
        idn_open_protocol::log::log(&format!("switcher: {text}"));
        self.events.emit(event, level, &text, fields);
    }
}

/// What of what was on air is back ([`Service::put_on_air`]).
#[derive(Default)]
pub(super) struct PutBack {
    program: Option<u32>,
    preview: Option<u32>,
    ftb: bool,
    /// The mixes whose program is.
    mixes: Vec<u32>,
    missing: Vec<Lost>,
}

impl PutBack {
    /// `label`: the program's.
    pub(super) fn to_json(&self, label: Option<&str>) -> Value {
        json!({"program": self.program, "label": label, "preview": self.preview,
            "ftb": self.ftb, "mixes": self.mixes, "missing": lost_json(&self.missing)})
    }

    pub(super) fn program(&self) -> Option<u32> {
        self.program
    }
}

/// A bus that couldn't be put back.
pub(super) struct Lost {
    /// The mix's name; `None`: the program's own.
    mix: Option<String>,
    /// `program` or `preview`.
    bus: String,
    error: String,
}

impl Lost {
    pub(super) fn new(mix: Option<&str>, bus: &str, error: String) -> Lost {
        Lost {
            mix: mix.map(str::to_owned),
            bus: bus.to_owned(),
            error,
        }
    }
}

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(mix) = &self.mix {
            write!(f, "the mix {mix}'s ")?;
        }
        write!(f, "{} ({})", self.bus, self.error)
    }
}

/// As the events and the state have them.
pub(super) fn lost_json(all: &[Lost]) -> Value {
    let one = |l: &Lost| json!({"bus": l.bus, "mix": l.mix, "error": l.error});
    all.iter().map(one).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a restart hands on: the scenes on program and preview by uid, and the fade.
    #[test]
    fn a_restart_hands_on_what_is_on_air() {
        let sw = Switcher::start(SwitcherConfig {
            name: "OnAir".into(),
            width: 320,
            height: 180,
            mdns: Some(false),
            gpu: false,
            ..Default::default()
        })
        .unwrap();
        // (Looked at in passing, at each change: the same.)
        let same = || assert_eq!(on_air(&sw.on_air_to_keep()), on_air(&sw.state_to_keep()));
        same();
        assert_eq!(on_air(&sw.state_to_keep()), None);
        let a = sw.add_input("A", crate::Source::Scene).unwrap();
        let b = sw.add_input("B", crate::Source::Scene).unwrap();
        sw.program(a).unwrap();
        sw.preview(b).unwrap();
        sw.ftb().unwrap();
        let kept = on_air(&sw.state_to_keep()).unwrap();
        assert!(kept["program"].is_string() && kept["preview"].is_string());
        let id = |v: &Value| sw.input_by_uid(v.as_str().unwrap());
        assert_eq!(
            (id(&kept["program"]), id(&kept["preview"])),
            (Some(a), Some(b))
        );
        assert_eq!(kept["ftb"], true);
        same();
        let mix = sw.add_mix("Side", 320, 180).unwrap();
        sw.mix_program(mix, b).unwrap();
        sw.tbar(0.4).unwrap();
        same();
        sw.cut().unwrap();
        same();
    }

    /// A transition under way, or held half way, counts as finished; a stinger past its cut
    /// point has swapped the scenes already.
    #[test]
    fn a_transition_half_done_counts_as_finished() {
        let stingers = json!([null, {"input": 9, "duration": 2.0, "cut": 1.0}]);
        let on = |kind: &str, position: f64, running: bool| {
            let of = json!({"program": 1, "preview": 2, "transition":
                {"kind": kind, "position": position, "running": running}});
            finished(&of, &stingers).0.as_u64()
        };
        assert_eq!(on("mix", 0.0, false), Some(1));
        assert_eq!(on("mix", 0.0, true), Some(2));
        assert_eq!(on("mix", 0.4, false), Some(2), "the T-bar");
        assert_eq!(on("stinger-2", 0.4, true), Some(2));
        assert_eq!(on("stinger-2", 0.6, true), Some(1), "swapped");
        assert_eq!(on("stinger-1", 0.6, true), Some(2), "an empty slot");
    }
}
