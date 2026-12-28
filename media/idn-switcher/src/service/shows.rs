//! Shows (§S.27): saved by name, their cues fired, Planning Center.

use super::*;

/// Whether a cue given, at a place, is the show's cue `k`: (the given one, its place, the
/// show's, the show's as shown, `k`).
type SameCue = fn(&crate::show::Cue, usize, &crate::show::Cue, &Value, usize) -> bool;

/// A cue as the state shows it: its addresses' secrets hidden.
fn shown_cue(c: &crate::show::Cue) -> Value {
    let mut v = c.to_json();
    hide_addresses(&mut v);
    v
}

/// A cue read from the state and sent back: its addresses whole again, as in `own` (the cue
/// it was, else the only one shown just so), else as in any of the show's (one copied from
/// another cue). The error: an address that can't be told from another shown alike.
pub(super) fn whole_cue(
    v: &mut Value,
    own: Option<&crate::show::Cue>,
    all: &[crate::show::Cue],
) -> Result<(), String> {
    let own = own.or_else(|| {
        let given = shown_cue(&crate::show::Cue::from_json(v).ok()?);
        let mut same = all.iter().filter(|c| shown_cue(c) == given);
        let first = same.next()?;
        same.all(|c| c == first).then_some(first)
    });
    if let Some(own) = own {
        whole_addresses(v, &own.to_json())?;
    }
    whole_copies(v, &all.iter().map(crate::show::Cue::to_json).collect())
}

/// The shows saved by name (`shows.json`).
/// (One that can't be read is set aside and said, not saved over with the one show
/// saved next.)
fn shows_in(store: &store::Store) -> serde_json::Map<String, Value> {
    store
        .value(SHOWS_FILE)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// The Planning Center token, if one is kept.
fn pco_in(store: &store::Store) -> Option<crate::show::Pco> {
    let v = store.value(PCO_FILE)?;
    Some(crate::show::Pco {
        app_id: v["app_id"].as_str()?.to_owned(),
        secret: v["secret"].as_str()?.to_owned(),
    })
}

impl Service {
    /// The shows saved by name.
    pub(super) fn saved_shows(&self) -> serde_json::Map<String, Value> {
        shows_in(&self.store)
    }

    /// The names of the shows saved (a list), for the state.
    pub(super) fn show_names(&self) -> Arc<Value> {
        self.store.shown(SHOWS_FILE, |store| {
            json!(shows_in(store).keys().collect::<Vec<_>>())
        })
    }

    /// Whether a Planning Center token is kept, for the state.
    pub(super) fn has_pco(&self) -> Arc<Value> {
        self.store
            .shown(PCO_FILE, |store| json!(pco_in(store).is_some()))
    }

    /// Puts `show` in place of the one here, in its file first, with the show held: a cue
    /// fired between the two wrote the old show over the new one's file.
    pub(super) fn new_show(&self, show: crate::show::Show) -> Result<(), String> {
        let mut r = self.show.lock_ok();
        self.store.write(SHOW_FILE, &show.to_json())?;
        *r = crate::show::Runner::new(show);
        Ok(())
    }

    /// The Planning Center token, if one is kept.
    pub(super) fn pco(&self) -> Option<crate::show::Pco> {
        pco_in(&self.store)
    }

    /// Fires cue `k` of the show (§S.27): the switcher's own actions here and now, in
    /// order; a mixer's, web and OSC ones on a thread of their own (a slow device never
    /// holds up the cut). The errors of its switcher and desk actions are answered; its
    /// web and OSC ones run after, into the show's errors (the state's) only.
    pub(super) fn fire_cue(&self, k: usize) -> Vec<String> {
        self.fire_chosen(|_| Ok(Some(k)))
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Fires the cue `choose` picks with the show held: which cue is next (or current) is
    /// read and the cue fired under one lock, so two Go's (a Go and a follow-on, two
    /// clients) fire two cues, never one twice, and a cue added meanwhile can't shift
    /// another into its place. `Ok(None)` from `choose`: nothing fired.
    pub(super) fn fire_chosen(
        &self,
        choose: impl FnOnce(&crate::show::Runner) -> Result<Option<usize>, String>,
    ) -> Result<Option<Vec<String>>, String> {
        let (k, cue, moved) = {
            let mut r = self.show.lock_ok();
            let Some(k) = choose(&r)? else {
                return Ok(None);
            };
            // (A show set meanwhile may be shorter: a panic here poisoned the show for
            // the whole API.)
            let Some(cue) = r.show.cues.get(k).cloned() else {
                return Ok(Some(vec![format!(
                    "cue {} is gone (the show changed)",
                    k + 1
                )]));
            };
            r.fire(k);
            // (Written after the cue's actions, below: the cut waited for the disk.)
            // (Its old errors go, and where the cues are is noted, with the show held: a
            // move of the cues takes the show's lock first.)
            let mut errors = self.show_errors.lock_ok();
            errors.list.retain(|(c, _)| *c != k);
            (k, cue, errors.moved)
        };
        let mut external = Vec::new();
        let mut failed = Vec::new();
        for a in cue.actions {
            match a {
                crate::show::Action::Switcher { command, body } => {
                    if let Err(e) = self.run_switcher_action(&command, body) {
                        failed.push(format!("{command}: {e}"));
                    }
                }
                crate::show::Action::Mixer { desk, snapshot, .. } if !desk.is_empty() => {
                    if let Err(e) = self.sw.desk_snapshot(&desk, &snapshot) {
                        failed.push(e);
                    }
                }
                other => external.push(other),
            }
        }
        // Where the cues are, kept (with the show held, as every write of it is: an older
        // show never written over a newer one).
        {
            let r = self.show.lock_ok();
            self.store.keep(SHOW_FILE, &r.show.to_json());
        }
        {
            // (Under cue `k` while the cues haven't moved since it fired.)
            let mut errors = self.show_errors.lock_ok();
            if errors.moved == moved {
                for e in &failed {
                    errors.add(k, e.clone());
                }
            }
        }
        self.show_changed();
        if !external.is_empty() {
            let (errors, version) = (self.show_errors.clone(), self.show_version.clone());
            let local = self.local_cue_web;
            std::thread::spawn(move || {
                for a in external {
                    if let Err(e) = crate::show::run_external(&a, local) {
                        let mut list = errors.lock_ok();
                        // Not kept once the cues have moved or the show was replaced: `k`
                        // may be another cue's place now. (Its answer was given already.)
                        if list.moved == moved {
                            list.add(k, e);
                            version.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            });
        }
        Ok(Some(failed))
    }

    /// The show's `if_version` (if given) against its version now: a UI that read an
    /// older show doesn't write over another's edit.
    pub(super) fn check_show_version(r: &mut crate::show::Runner, v: &Value) -> Result<(), String> {
        match &v["if_version"] {
            Value::Null => Ok(()),
            want => {
                let now = r.version();
                if want.as_u64() == Some(now) {
                    Ok(())
                } else {
                    Err(format!(
                        "the show changed meanwhile (its version is {now}): read it again"
                    ))
                }
            }
        }
    }

    /// An edit of the show's cues, whole under one lock (`if_version` checked): `edit`
    /// changes the cues, each with where it was (`None`: a new one), and answers what the
    /// command answers. Kept, the places followed; a cue changed or removed loses its errors;
    /// the answer gets the show's new version.
    pub(super) fn edit_cues(
        &self,
        v: &Value,
        edit: impl FnOnce(&mut Vec<(Option<usize>, crate::show::Cue)>) -> Result<Value, String>,
    ) -> Result<Value, String> {
        let mut r = self.show.lock_ok();
        Self::check_show_version(&mut r, v)?;
        let mut cues: Vec<_> = r
            .show
            .cues
            .iter()
            .cloned()
            .enumerate()
            .map(|(k, c)| (Some(k), c))
            .collect();
        let mut out = edit(&mut cues)?;
        if cues.len() > crate::show::MAX_CUES {
            return Err(format!("at most {} cues", crate::show::MAX_CUES));
        }
        let old_of_new: Vec<Option<usize>> = cues.iter().map(|c| c.0).collect();
        let show = crate::show::Show {
            cues: cues.into_iter().map(|c| c.1).collect(),
            ..r.show.clone()
        };
        self.store.write(SHOW_FILE, &show.to_json())?;
        // The cues' errors follow their cues (a removed cue's go, and a changed one's: they
        // are of what it was).
        let same = |k: usize| {
            let j = old_of_new.iter().position(|o| *o == Some(k))?;
            (show.cues.get(j) == r.show.cues.get(k)).then_some(j)
        };
        self.show_errors.lock_ok().follow(same);
        r.rearrange(show, &old_of_new);
        out["version"] = json!(r.version());
        Ok(out)
    }

    /// A show's cues (`v`, as `show_set` is given them), read from the state with their
    /// addresses' secrets hidden, whole again as `was` has them. Each cue takes its own:
    /// the one it was read from (shown just so), else the one of its name, else the one in
    /// its place, so cues moved about keep their own stream keys, shown alike.
    pub(super) fn whole_show(v: &mut Value, was: &crate::show::Show) -> Result<(), String> {
        let Some(cues) = v.get_mut("cues").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        let shown: Vec<Value> = was.cues.iter().map(shown_cue).collect();
        let given: Vec<Option<crate::show::Cue>> = cues
            .iter()
            .map(|c| crate::show::Cue::from_json(c).ok())
            .collect();
        let mut own: Vec<Option<usize>> = vec![None; cues.len()];
        let mut left: Vec<usize> = (0..was.cues.len()).collect();
        // (Every cue left as it was takes its own before any changed one looks.)
        let ways: [SameCue; 3] = [
            |c, _, _, shown, _| shown_cue(c) == *shown,
            |c, _, old, _, _| !c.name.is_empty() && c.name == old.name,
            |_, at, _, _, k| at == k,
        ];
        for by in ways {
            for (at, c) in given.iter().enumerate() {
                let Some(c) = c.as_ref().filter(|_| own[at].is_none()) else {
                    continue;
                };
                if let Some(i) = left
                    .iter()
                    .position(|&k| by(c, at, &was.cues[k], &shown[k], k))
                {
                    own[at] = Some(left.remove(i));
                }
            }
        }
        for (cue, own) in cues.iter_mut().zip(own) {
            whole_cue(cue, own.map(|k| &was.cues[k]), &was.cues)?;
        }
        Ok(())
    }

    /// The show changed: the clients' long poll answers.
    pub(super) fn show_changed(&self) {
        self.show_version
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// A cue's switcher command: an `input` or `camera` given by label becomes that input's
    /// number, in its own place where the command has that field (`monitor_solo`, `iso_add`,
    /// `stinger`), else as the `id`.
    pub(super) fn run_switcher_action(&self, command: &str, mut body: Value) -> Result<(), String> {
        for key in ["input", "camera"] {
            if let Some(label) = body[key].as_str().map(str::to_owned) {
                let id = self
                    .sw
                    .input_by_label(&label)
                    .ok_or(format!("no input {label:?}"))?;
                if checked::takes(command, key) {
                    body[key] = json!(id);
                } else if checked::takes_input(command) {
                    if let Some(b) = body.as_object_mut() {
                        b.remove(key);
                    }
                    body["id"] = json!(id);
                }
            }
        }
        // (Checked when the show is read too; again here, for a show from before.)
        crate::show::cue_may_run(command)?;
        self.command(command, &body).map(|_| ())
    }

    /// The scene an input goes on a bus in (§S.3): itself if it is a scene; else the
    /// scene made for it once ("LABEL (scene)": the input over the whole picture, the
    /// global layers on it), found again by that label. For a starter's cues, which put
    /// its titles on program; the API refuses an input that isn't a scene.
    pub(super) fn scene_for(&self, id: u32) -> Result<u32, String> {
        let inputs = self.sw.input_names();
        let input = inputs
            .iter()
            .find(|i| i.id == id)
            .ok_or(format!("no input {id}"))?;
        if input.scene {
            return Ok(id);
        }
        let label = format!("{} (scene)", input.label);
        // One made before: of that label, the input over it (not a global layer's copy).
        let found = inputs.iter().find(|i| {
            i.scene
                && i.label == label
                && self.sw.scene(i.id).is_some_and(|items| {
                    items.iter().any(|it| {
                        it.source == crate::scene::ItemSource::Input(id) && it.global.is_none()
                    })
                })
        });
        if let Some(scene) = found {
            return Ok(scene.id);
        }
        let scene = self
            .sw
            .add_input_as(&label, Source::Scene, &super::saved::new_uid())
            .map_err(|e| e.to_string())?;
        let mut items = self.sw.scene(scene).unwrap_or_default();
        items.insert(
            0,
            crate::scene::Item {
                source: crate::scene::ItemSource::Input(id),
                name: input.label.clone(),
                ..Default::default()
            },
        );
        items.truncate(crate::scene::MAX_ITEMS);
        self.sw.scene_items(scene, items)?;
        self.save_scenes();
        idn_open_protocol::log::log(&format!(
            "switcher: {} put on a bus by a starter's cue: given the scene {label:?}",
            Value::from(input.label.as_str())
        ));
        Ok(scene)
    }

    /// A bus command's body (`program`, `preview`, `mix_program`, `mix_preview`) of a
    /// starter's cue whose input isn't a scene: that input's scene in its place (by
    /// label). Whether it changed.
    pub(super) fn bus_body_in_scene(&self, command: &str, body: &mut Value) -> bool {
        if !matches!(
            command,
            "program" | "preview" | "mix_program" | "mix_preview"
        ) {
            return false;
        }
        let inputs = self.sw.input_names();
        let found = if let Some(n) = body["id"].as_u64() {
            inputs.into_iter().find(|i| u64::from(i.id) == n)
        } else {
            ["id", "input", "camera"]
                .iter()
                .find_map(|k| body[*k].as_str())
                .and_then(|l| inputs.into_iter().find(|i| i.label == l))
        };
        let Some(input) = found else { return false };
        if input.scene {
            return false;
        }
        match self.scene_for(input.id) {
            Ok(scene) => {
                if let Some(o) = body.as_object_mut() {
                    for k in ["id", "input", "camera"] {
                        o.remove(k);
                    }
                    o.insert("input".into(), json!(self.label_of(scene)));
                }
                true
            }
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "switcher: a scene for {}: {e}",
                    Value::from(input.label.as_str())
                ));
                false
            }
        }
    }
}
