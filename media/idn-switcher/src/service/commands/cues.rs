//! The show's commands: setups (§S.28), the show and its cues (§S.27), and Planning
//! Center's.

use super::*;

/// A cue given to `cue_add` or `cue_update`, the addresses it was shown without their
/// secrets whole again (`own`: the cue it changes).
fn cue_from(
    mut v: Value,
    own: Option<&crate::show::Cue>,
    cues: &[(Option<usize>, crate::show::Cue)],
) -> Result<crate::show::Cue, String> {
    let all: Vec<_> = cues.iter().map(|c| c.1.clone()).collect();
    super::super::shows::whole_cue(&mut v, own, &all)?;
    crate::show::Cue::from_json(&v).map_err(|e| hide_in_text(&e, &v))
}

impl Service {
    /// A setup saved (§S.28): {"name"}.
    pub(super) fn cmd_setup_save(&self, c: &Call<'_>) -> Result<Value, String> {
        done(self.setup_save(c.v["name"].as_str().unwrap_or("")))
    }

    /// A setup loaded (§S.28): {"name"}; answers what of it isn't here as it was saved.
    pub(super) fn cmd_setup_load(&self, c: &Call<'_>) -> Result<Value, String> {
        let missing = self.setup_load(c.v["name"].as_str().unwrap_or(""))?;
        Ok(json!({ "missing": missing }))
    }

    /// A setup deleted (§S.28): {"name"}.
    pub(super) fn cmd_setup_delete(&self, c: &Call<'_>) -> Result<Value, String> {
        done(
            self.store
                .remove(&Self::setup_file(c.v["name"].as_str().unwrap_or(""))?)
                .map_err(|e| format!("deleting the setup: {e}")),
        )
    }

    /// The show (§S.27): the next cue fired.
    pub(super) fn cmd_cue_go(&self, c: &Call<'_>) -> Result<Value, String> {
        // (From the follow-on: only if that cue is still the next.)
        let if_next = c.v["if_next"].as_u64().map(|n| n as usize);
        let fired = self.fire_chosen(|r| match (r.next, if_next) {
            (next, Some(want)) if next != Some(want) => Ok(None),
            (Some(k), _) => Ok(Some(k)),
            (None, _) => Err("the show is at its end".into()),
        })?;
        Ok(json!({"errors": fired.unwrap_or_default()}))
    }

    /// The cue before the current one fired again.
    pub(super) fn cmd_cue_back(&self, _c: &Call<'_>) -> Result<Value, String> {
        let fired = self.fire_chosen(|r| {
            r.current
                .and_then(|(cur, _)| (0..cur).rev().find(|&i| !r.show.cues[i].header()))
                .map(Some)
                .ok_or_else(|| "no cue before this one".to_owned())
        })?;
        Ok(json!({"errors": fired.unwrap_or_default()}))
    }

    /// A cue stood by on (`cue_standby`) or fired (`cue_fire`).
    pub(super) fn cmd_cue_standby_or_fire(&self, c: &Call<'_>) -> Result<Value, String> {
        let (cmd, v) = (c.name, c.v);
        // `n`, or `cue` as the spec gives it.
        let n = v["n"]
            .as_u64()
            .or_else(|| v["cue"].as_u64())
            .filter(|&n| n >= 1)
            .ok_or("n: a cue, from 1")? as usize;
        let len = self.show.lock_ok().show.cues.len();
        if n > len {
            return Err(format!("cues are 1 to {len}"));
        }
        // A header is a heading in the list: nothing to fire or stand by on.
        if self
            .show
            .lock_ok()
            .show
            .cues
            .get(n - 1)
            .is_some_and(|c| c.header())
        {
            return Err(format!("cue {n} is a header"));
        }
        if cmd == "cue_fire" {
            Ok(json!({"errors": self.fire_cue(n - 1)}))
        } else {
            done(self.show.lock_ok().standby(n - 1))
        }
    }

    /// The show as a whole: {"show", "if_version"}.
    pub(super) fn cmd_show_set(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let mut r = self.show.lock_ok();
        // (Read from the state and sent back: its addresses whole again.)
        let mut given = v["show"].clone();
        Self::whole_show(&mut given, &r.show)?;
        let show = crate::show::Show::from_json(&given).map_err(|e| hide_in_text(&e, &given))?;
        // (`if_version`: only over the show it was read from.)
        Self::check_show_version(&mut r, v)?;
        self.store.write(SHOW_FILE, &show.to_json())?;
        r.replace(show);
        // (Its cues' errors were the old show's.)
        self.show_errors.lock_ok().clear();
        Ok(json!({"version": r.version()}))
    }

    /// One cue's edits (each with `if_version`, optional): added at `at` (from 1; the
    /// end if missing), changed (the keys given), deleted, moved to `to`.
    pub(super) fn cmd_cue_add(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        self.edit_cues(v, |cues| {
            let mut cue = match &v["cue"] {
                Value::Null => crate::show::Cue {
                    kind: "item".into(),
                    ..Default::default()
                },
                // (A copy of a cue read from the state: its addresses whole again.)
                c => cue_from(c.clone(), None, cues)?,
            };
            let at = match v["at"].as_u64() {
                Some(a) if a >= 1 && a as usize <= cues.len() + 1 => a as usize - 1,
                Some(_) => return Err(format!("at: 1 to {}", cues.len() + 1)),
                None => cues.len(),
            };
            if v["cue"]["name"].is_null() {
                cue.name = format!("Cue {}", cues.len() + 1);
            }
            cues.insert(at, (None, cue));
            Ok(json!({"n": at + 1}))
        })
    }

    /// A cue changed (`cue_update`), deleted (`cue_delete`) or moved (`cue_move`).
    pub(super) fn cmd_cue_edit(&self, c: &Call<'_>) -> Result<Value, String> {
        let (cmd, v) = (c.name, c.v);
        let n = v["n"]
            .as_u64()
            .filter(|&n| n >= 1)
            .ok_or("n: a cue, from 1")? as usize;
        self.edit_cues(v, |cues| {
            if n > cues.len() {
                return Err(format!("cues are 1 to {}", cues.len()));
            }
            match cmd {
                "cue_update" => {
                    let was = cues[n - 1].1.clone();
                    let mut c = was.to_json();
                    for (k, x) in v["cue"].as_object().ok_or("cue: the keys to change")? {
                        c[k] = x.clone();
                    }
                    cues[n - 1].1 = cue_from(c, Some(&was), cues)?;
                    Ok(json!({"n": n}))
                }
                "cue_delete" => {
                    cues.remove(n - 1);
                    Ok(json!({}))
                }
                _ => {
                    let to = v["to"]
                        .as_u64()
                        .filter(|&t| t >= 1 && t as usize <= cues.len());
                    let to = to.ok_or(format!("to: 1 to {}", cues.len()))? as usize;
                    let c = cues.remove(n - 1);
                    cues.insert(to - 1, c);
                    Ok(json!({"n": to}))
                }
            }
        })
    }

    /// A new show (`show_new`), or a saved one loaded (`show_load`): {"name"}.
    pub(super) fn cmd_show_new_or_load(&self, c: &Call<'_>) -> Result<Value, String> {
        let name = c.v["name"].as_str().unwrap_or("").trim().to_owned();
        // A saved show is read as at startup: an action this build no longer
        // takes (a check added since) is left out and named, not the show refused.
        let (show, notes) = if c.name == "show_new" {
            let show = crate::show::Show {
                name,
                ..Default::default()
            };
            (show, Vec::new())
        } else {
            let saved = self.saved_shows();
            self.store.known(SHOWS_FILE)?;
            let v = saved.get(&name).ok_or(format!("no show {name:?}"))?;
            crate::show::Show::from_saved_or_err(v).map_err(|(e, _)| e)?
        };
        self.new_show(show)?;
        self.show_errors.lock_ok().clear();
        self.forget_show_steps();
        if notes.is_empty() {
            Ok(json!({}))
        } else {
            idn_open_protocol::log::log(&format!(
                "switcher: show loaded without what this build can't run: {}",
                notes.join("; ")
            ));
            Ok(json!({"left_out": notes}))
        }
    }

    /// The show saved by a name (`show_save`), or a saved one deleted (`show_delete`):
    /// {"name"}.
    pub(super) fn cmd_show_save_or_delete(&self, c: &Call<'_>) -> Result<Value, String> {
        let name = c.v["name"].as_str().unwrap_or("").trim().to_owned();
        if name.is_empty() {
            return Err("name: the show's".into());
        }
        // (With the show held from the read to the write: of two saved at once, one was
        // lost.)
        let mut r = self.show.lock_ok();
        let mut saved = self.saved_shows();
        self.store.known(SHOWS_FILE)?;
        if c.name == "show_delete" {
            saved.remove(&name).ok_or(format!("no show {name:?}"))?;
            return done(self.store.write(SHOWS_FILE, &Value::Object(saved)));
        }
        let mut show = r.show.clone();
        show.name = name.clone();
        let v = show.to_json();
        saved.insert(name, v.clone());
        self.store.write(SHOWS_FILE, &Value::Object(saved))?;
        // The show has this name from now on, after a restart too.
        r.rename(show.name);
        done(self.store.write(SHOW_FILE, &v))
    }

    /// Planning Center (§S.27): the user's personal access token, kept on this
    /// machine only.
    pub(super) fn cmd_pco_login(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let pco = crate::show::Pco {
            app_id: v["app_id"].as_str().unwrap_or("").trim().to_owned(),
            secret: v["secret"].as_str().unwrap_or("").trim().to_owned(),
        };
        if pco.app_id.is_empty() || pco.secret.is_empty() {
            return Err("app_id and secret: a personal access token".into());
        }
        pco.plans()?;
        // Readable by this user only, as every file holding a password (a token
        // is one); its set-aside copies keep that mode.
        let body = json!({"app_id": pco.app_id, "secret": pco.secret}).to_string();
        done(
            self.store
                .saving()
                .write_bytes(PCO_FILE, body.as_bytes())
                .map_err(|e| format!("saving {PCO_FILE}: {e}")),
        )
    }

    /// The Planning Center token forgotten.
    pub(super) fn cmd_pco_logout(&self, _c: &Call<'_>) -> Result<Value, String> {
        use idn_common::fsutil::{remove_set_asides, set_aside_copies};
        // The token gone from the disk: the file, and any copy of it set aside as
        // damaged. (Both tried before either's failure is answered: it was answered as done
        // with the token still there.)
        let gone = self.store.remove(PCO_FILE);
        let path = self.store.path(PCO_FILE);
        remove_set_asides(&path);
        if let Err(e) = gone
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("forgetting the token: removing {PCO_FILE}: {e}"));
        }
        if let Some(copy) = set_aside_copies(&path).first() {
            let name = copy.file_name().unwrap_or_default().to_string_lossy();
            return Err(format!(
                "forgetting the token: its copy {name} couldn't be removed"
            ));
        }
        Ok(json!({}))
    }

    /// Planning Center's plans.
    pub(super) fn cmd_pco_plans(&self, _c: &Call<'_>) -> Result<Value, String> {
        let pco = self.pco().ok_or("no Planning Center token yet")?;
        Ok(json!({"plans": pco.plans()?}))
    }

    /// A Planning Center plan imported as the show: {"service_type", "plan"}.
    pub(super) fn cmd_pco_import(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let pco = self.pco().ok_or("no Planning Center token yet")?;
        let show = pco.import(
            v["service_type"].as_str().ok_or("service_type")?,
            v["plan"].as_str().ok_or("plan")?,
        )?;
        self.new_show(show)?;
        self.show_errors.lock_ok().clear();
        self.forget_show_steps();
        Ok(json!({}))
    }
}
