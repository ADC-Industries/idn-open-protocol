//! What is kept of the program itself between runs (`program.json`): its transition, its
//! stingers, its sound and its captions' settings, given back at every start. What is on
//! program and preview is not: after a stop or a crash the program starts black. Only a
//! restart the switcher makes itself (a new format) hands it on ([`keep_on_air`]).

use super::*;
use std::collections::BTreeMap;

/// The program's transition, stingers, sound and captions' settings.
pub(super) const PROGRAM_FILE: &str = "program.json";
/// What was on program and preview as the switcher restarted itself: read once.
const ON_AIR_FILE: &str = "on-air.json";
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

/// What is on program and preview, by uid, and whether it is faded to black.
fn on_air(sw: &Switcher) -> Value {
    let st = sw.state_to_keep();
    json!({
        "program": setups::uid_of(&st, &st["program"]),
        "preview": setups::uid_of(&st, &st["preview"]),
        "ftb": st["ftb"]["on"],
        "at": idn_common::epoch::now().as_secs(),
    })
}

/// Leaves what is on air for the start that follows at once: written just before the
/// switcher restarts itself, never otherwise.
pub(super) fn keep_on_air(sw: &Switcher, store: &store::Store) {
    store.keep(ON_AIR_FILE, &on_air(sw));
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

    /// Keeps `program.json` up to date as the state changes, and gives the waiting parts
    /// back once they can be (their input came, the Node is there).
    pub(super) fn keep_program_saved(self: &Arc<Self>) -> std::io::Result<()> {
        let what = "the saving of the switcher's program";
        let mut version = 0;
        self.keep_thread("program-save", "program", what, move |service, rounds| {
            while let Some(api) = service.upgrade() {
                api.place_waiting();
                api.save_program();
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

    /// Puts back what was on program and preview if the switcher restarted itself no
    /// longer than `within` ago; else the program stays black. The file goes either way: it
    /// serves one start.
    pub(super) fn restore_on_air(&self, within: Duration) {
        let Some(was) = self.store.value(ON_AIR_FILE) else {
            return;
        };
        if let Err(e) = self.store.remove(ON_AIR_FILE) {
            idn_open_protocol::log::log(&format!("switcher: {ON_AIR_FILE}: {e}"));
        }
        let now = idn_common::epoch::now().as_secs();
        if was["at"]
            .as_u64()
            .is_none_or(|at| now.abs_diff(at) > within.as_secs())
        {
            return;
        }
        // (Black first: what was faded out isn't seen for a moment.)
        if was["ftb"] == true {
            self.sw.black_at_once();
        }
        type Put = fn(&Switcher, u32) -> Result<(), String>;
        let buses: [(&str, Put); 2] = [
            ("program", Switcher::program),
            ("preview", Switcher::preview),
        ];
        for (bus, put) in buses {
            if let Some(id) = self.by_uid(&was[bus])
                && let Err(e) = put(&self.sw, id)
            {
                idn_open_protocol::log::log(&format!("switcher: the {bus} as it was: {e}"));
            }
        }
    }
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
        let empty = on_air(&sw);
        assert_eq!(
            (&empty["program"], &empty["preview"], &empty["ftb"]),
            (&Value::Null, &Value::Null, &json!(false))
        );
        let a = sw.add_input("A", crate::Source::Scene).unwrap();
        let b = sw.add_input("B", crate::Source::Scene).unwrap();
        sw.program(a).unwrap();
        sw.preview(b).unwrap();
        sw.ftb().unwrap();
        let kept = on_air(&sw);
        assert!(kept["program"].is_string() && kept["preview"].is_string());
        let id = |v: &Value| sw.input_by_uid(v.as_str().unwrap());
        assert_eq!(
            (id(&kept["program"]), id(&kept["preview"])),
            (Some(a), Some(b))
        );
        assert_eq!(kept["ftb"], true);
    }
}
