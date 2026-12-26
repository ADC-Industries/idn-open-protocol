//! Routing presets (§A.11) and the site's templates (idn-site-manager.md §SM.5.1): saved, deleted, recalled,
//! and sent to machines.

use super::*;

/// Saves of presets and templates take turns: two at once each read the list, and the
/// second's write lost the first's change.
static SAVING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What keeps the site's templates, or one of them, from being read, by the Site Manager's
/// folder and the template's name.
static TEMPLATES_SAID: idn_common::log::Troubles = idn_common::log::Troubles::new();

/// A file of the Site Manager's own that is read, changed and saved whole, and what there is
/// of it: while it can't be read, nothing is saved in its place, nor is it taken as not set
/// ([`unread`]).
pub(crate) use idn_common::fsutil::{Saved as Kept, read_saved as read_kept};

/// The refusal of a change while what it changes can't be read ([`Kept::Unread`]).
pub(crate) fn unread(why: &str) -> SiteError {
    Code::Busy.why(format!(
        "what is saved can't be read now, so nothing is changed: {why}"
    ))
}

use crate::settings::MACHINE_OWN;

/// No preset of that name.
fn no_preset(name: &str) -> SiteError {
    Code::NotFound.why(format!("no preset {name:?}"))
}

impl State {
    /// The routing presets ([`State::kept_presets`]) to look at: none while their file
    /// can't be read (said once).
    pub(super) fn presets(&self) -> Vec<serde_json::Value> {
        self.kept_presets().unwrap_or_default()
    }

    /// The routing presets: `[{name, saved, receivers: [...]}]`, from their file. A
    /// damaged file is set aside and said; one that can't be read now is an error, not taken
    /// as none (the next save wrote that over all of them).
    pub(super) fn kept_presets(&self) -> Result<Vec<serde_json::Value>, SiteError> {
        let say = |e: &str| self.log_named(&format!("site manager: {e}"));
        let file = self.dir.join(presets::FILE);
        let list = match read_kept(&file, |b| {
            serde_json::from_slice::<serde_json::Value>(b)
                .ok()
                .and_then(|v| v["presets"].as_array().cloned())
        }) {
            Kept::Read(list) => list,
            Kept::Damaged(e) => {
                say(&e);
                None
            }
            Kept::Unread(e) => {
                if idn_common::log::file_trouble(&file, Some(&e)) {
                    say(&e);
                }
                return Err(unread(&e));
            }
        };
        idn_common::log::file_trouble(&file, None);
        Ok(list.unwrap_or_default())
    }

    pub(super) fn write_presets(&self, list: &[serde_json::Value]) -> Result<(), SiteError> {
        let body = serde_json::json!({ "presets": list }).to_string();
        idn_common::fsutil::write_private(&self.dir.join(presets::FILE), body.as_bytes())?;
        crate::files::changed(&self.dir);
        Ok(())
    }

    /// Saves every receiver's routes now as `name` (replacing one of that name): how
    /// many receivers it holds.
    pub(super) fn save_preset(&self, name: &str) -> Result<usize, SiteError> {
        let _turn = SAVING.lock_ok();
        if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
            return Err("a preset's name: 1 to 60 characters".into());
        }
        let receivers = presets::snapshot(&self.named_reports());
        if receivers.is_empty() {
            return Err(Code::Conflict.why("no receivers in the site to save"));
        }
        let mut list = self.kept_presets()?;
        if list.len() >= 100 && !list.iter().any(|p| p["name"] == name) {
            return Err(Code::TooMany.why("at most 100 presets"));
        }
        list.retain(|p| p["name"].as_str() != Some(name));
        let saved = idn_common::epoch::secs();
        let n = receivers.len();
        list.push(serde_json::json!({"name": name, "saved": saved, "receivers": receivers}));
        list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        self.write_presets(&list)?;
        self.log(&format!(
            "panel: routing preset {name:?} saved ({n} receivers)"
        ));
        Ok(n)
    }

    pub(super) fn delete_preset(&self, name: &str) -> Result<(), SiteError> {
        let _turn = SAVING.lock_ok();
        let mut list = self.kept_presets()?;
        let before = list.len();
        list.retain(|p| p["name"].as_str() != Some(name));
        if list.len() == before {
            return Err(no_preset(name));
        }
        self.write_presets(&list)?;
        self.log(&format!("panel: routing preset {name:?} deleted"));
        Ok(())
    }

    /// Recalls preset `name`: each of its receivers set to its saved routes, one message
    /// a machine; each machine's result (`ok`, `unchanged`, `offline` or the error).
    pub(super) fn recall_preset(&self, name: &str) -> Result<serde_json::Value, SiteError> {
        let p = self
            .kept_presets()?
            .into_iter()
            .find(|p| p["name"].as_str() == Some(name))
            .ok_or_else(|| no_preset(name))?;
        let reports = self.named_reports();
        // The changes, by machine.
        let mut by_fp: std::collections::BTreeMap<
            String,
            (String, Vec<idn_open_protocol::node::routing::RouteChange>),
        > = Default::default();
        for rx in p["receivers"].as_array().into_iter().flatten() {
            let fp = rx["fingerprint"].as_str().unwrap_or("").to_owned();
            let receiver = rx["receiver"].as_str().unwrap_or("");
            let entry = by_fp
                .entry(fp.clone())
                .or_insert_with(|| (rx["machine"].as_str().unwrap_or("").to_owned(), Vec::new()));
            let now = reports
                .iter()
                .find(|r| r.fingerprint == fp)
                .map(|r| presets::current(r, receiver))
                .unwrap_or_default();
            entry
                .1
                .extend(presets::changes(receiver, &now, &presets::saved_routes(rx)));
        }
        let mut results = Vec::new();
        let mut total = 0;
        for (fp, (saved_as, changes)) in by_fp {
            let report = reports.iter().find(|r| r.fingerprint == fp);
            // (Its name now; one that doesn't report, as it was saved.)
            let machine = report
                .and_then(|r| r.report.attr("name"))
                .filter(|n| !n.is_empty())
                .map_or(saved_as, str::to_owned);
            let result = if report.is_none() {
                "offline".to_owned()
            } else if changes.is_empty() {
                "unchanged".to_owned()
            } else {
                match self
                    .authority
                    .route_node(&fp, &changes, std::time::Duration::from_secs(5))
                {
                    Ok(reply) if reply.attr("ok") == Some("true") => {
                        total += changes.len();
                        "ok".to_owned()
                    }
                    Ok(reply) => reply
                        .attr("error")
                        .unwrap_or("the machine refused")
                        .to_owned(),
                    Err(e) => e.to_string(),
                }
            };
            results
                .push(serde_json::json!({"fingerprint": fp, "machine": machine, "result": result}));
        }
        self.log(&format!(
            "panel: routing preset {name:?} recalled ({total} route changes)"
        ));
        Ok(serde_json::json!({"ok": true, "changes": total, "results": results}))
    }

    /// The site's templates (idn-site-manager.md §SM.5.1): `[{name, settings}]` by name,
    /// from the site's one settings store (§SM.5.4; a template whose JSON can't be read is
    /// said and left out).
    pub(super) fn templates(&self) -> Vec<serde_json::Value> {
        // (Read for every status: each trouble said once.)
        let of = |name: &str| format!("{} {name}", self.dir.display());
        let kept = match self.settings.of_kind(crate::site_settings::Kind::Template) {
            Ok(kept) => {
                TEMPLATES_SAID.over(&of(""));
                kept
            }
            Err(e) => {
                if TEMPLATES_SAID.is_new(&of(""), &e.to_string()) {
                    self.log_named(&format!("site manager: templates: {e}"));
                }
                Vec::new()
            }
        };
        kept.into_iter()
            .filter_map(
                |e| match serde_json::from_str::<serde_json::Value>(&e.value) {
                    Ok(settings) => {
                        TEMPLATES_SAID.over(&of(&e.name));
                        Some(serde_json::json!({"name": e.name, "settings": settings}))
                    }
                    Err(err) => {
                        if TEMPLATES_SAID.is_new(&of(&e.name), &err.to_string()) {
                            self.log_named(&format!("site manager: template {:?}: {err}", e.name));
                        }
                        None
                    }
                },
            )
            .collect()
    }

    /// Saves (or, with no settings, deletes) the template `name` (a machine's own keys,
    /// [`MACHINE_OWN`], left out).
    pub(super) fn save_template(
        &self,
        name: &str,
        settings: Option<serde_json::Value>,
    ) -> Result<(), SiteError> {
        let _turn = SAVING.lock_ok();
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
            return Err("a template's name: 1 to 60 characters".into());
        }
        use crate::site_settings::{Kind, Scope};
        if let Some(mut s) = settings {
            // Its PIN kept (a hash) when a save of its Simple mode group gives no new one.
            // (Not known now: refused. Taken as none, the save dropped it.)
            let kept = self
                .settings
                .of_kind(Kind::Template)
                .map_err(|_| unread("the site's templates"))?;
            let kept_pin = kept
                .iter()
                .find(|t| t.name == name)
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t.value).ok())
                .and_then(|t| t["panel_pin"].as_str().map(str::to_owned));
            // (The status shows a template's PIN as `pin_set`, never its hash: a template
            // read from it and saved back carries that, not a setting.)
            let from_status = s
                .as_object_mut()
                .and_then(|o| o.remove("pin_set"))
                .is_some();
            let mut s = machine_settings(&s)?;
            // A machine's own settings never in a template (one written
            // straight to the API carried them to every machine it was applied to).
            for k in MACHINE_OWN {
                s.remove(*k);
            }
            // Its PIN kept when no new one is given with its Simple mode group, or when the
            // template comes back from the status (its PIN hidden there); not otherwise (a
            // template saved without the group dropping its PIN kept it).
            if let Some(h) = kept_pin
                && (from_status || s.contains_key("panel_site_only"))
                && !s.contains_key("panel_pin")
            {
                s.insert("panel_pin".into(), h.into());
            }
            let text = serde_json::Value::Object(s).to_string();
            self.settings
                .put(Kind::Template, &Scope::Site, name, &text)?;
        } else {
            self.settings.remove(Kind::Template, &Scope::Site, name)?;
        }
        Ok(())
    }

    /// Sends `settings` to each machine of `to` (idn-site-manager.md §SM.5.1): each one's result.
    pub(super) fn apply(&self, v: &serde_json::Value) -> Result<serde_json::Value, SiteError> {
        let settings = machine_settings(&v["settings"])?;
        self.send_settings(&strings(&v["to"]), &settings)
    }

    /// `POST /api/v1/apply_template {name, to}`: the template's settings to the machines
    /// `to`, its machine-own keys left out whatever an older template holds.
    pub(super) fn apply_template(
        &self,
        v: &serde_json::Value,
    ) -> Result<serde_json::Value, SiteError> {
        let name = v["name"].as_str().unwrap_or("").trim();
        let t = self
            .templates()
            .into_iter()
            .find(|t| t["name"].as_str() == Some(name))
            .ok_or_else(|| Code::NotFound.why(format!("no template {name:?}")))?;
        let mut settings = machine_settings(&t["settings"])?;
        for k in MACHINE_OWN {
            settings.remove(*k);
        }
        self.send_settings(&strings(&v["to"]), &settings)
    }

    /// `POST /api/v1/copy_settings {from, to, groups, pin}`: the groups (default
    /// [`COPY_DEFAULT`](crate::settings::COPY_DEFAULT)) of the machine `from`'s settings
    /// now, onto the machines `to`. Never a machine's own keys nor its PIN (a `pin` given
    /// with the Simple mode group sets theirs).
    pub(super) fn copy_settings(
        &self,
        v: &serde_json::Value,
    ) -> Result<serde_json::Value, SiteError> {
        let from = v["from"].as_str().unwrap_or("");
        let mut groups = strings(&v["groups"]);
        if groups.is_empty() {
            groups = crate::settings::COPY_DEFAULT
                .iter()
                .map(|g| (*g).to_owned())
                .collect();
        }
        let keys = crate::settings::copy_keys(&groups)?;
        // Its report on the trust connection, else asked over the link.
        let report = self
            .authority
            .node_report_now(from, crate::settings::REPORT_OVER_LINK_WAIT)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotConnected && !self.ways().known(from) {
                    // (Said to be offline, it was waited for.)
                    Code::NotFound.why("the machine to copy from: no such machine")
                } else if e.kind() == std::io::ErrorKind::NotConnected {
                    Code::MachineOffline.why(
                        "the machine to copy from isn't reporting now (offline, or no IDN Node)",
                    )
                } else {
                    idn_common::code::said_as(&e, format_args!("the machine to copy from: {e}"))
                        .into()
                }
            })?;
        let values = crate::settings::values_of(&report.report);
        let mut out: serde_json::Map<String, serde_json::Value> = keys
            .iter()
            .map(|k| ((*k).to_owned(), values.get(*k).cloned().unwrap_or_default()))
            .collect();
        if groups.iter().any(|g| g == "panel")
            && let Some(p) = v["pin"].as_str().filter(|p| !p.trim().is_empty())
        {
            out.insert("pin".into(), p.into());
        }
        let settings = machine_settings(&serde_json::Value::Object(out))?;
        let to: Vec<String> = strings(&v["to"])
            .into_iter()
            .filter(|fp| fp != from)
            .collect();
        self.send_settings(&to, &settings)
    }

    /// Sends checked `settings` to each machine of `to` at once: each one's result.
    fn send_settings(
        &self,
        to: &[String],
        settings: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value, SiteError> {
        if to.is_empty() || settings.is_empty() {
            return Err("give the machines (to) and the settings".into());
        }
        let attrs: Vec<(String, String)> = settings
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_owned()))
            .collect();
        let refs: Vec<(&str, &str)> = attrs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        // Each machine once: a list naming one a thousand times sent it a thousand messages,
        // each on a thread of its own.
        let mut seen = std::collections::BTreeSet::new();
        let to: Vec<&String> = to.iter().filter(|fp| seen.insert(fp.as_str())).collect();
        // Many machines at once: one that is slow to answer doesn't hold up the others.
        let results: Vec<serde_json::Value> = std::thread::scope(|sc| {
            let mut out = Vec::with_capacity(to.len());
            for part in to.chunks(SEND_AT_ONCE) {
                let hs: Vec<_> = part
                    .iter()
                    .map(|fp| {
                        let refs = &refs;
                        sc.spawn(move || {
                            let r = self.authority.set_node(fp, refs, Duration::from_secs(8));
                            let error = match r {
                                Ok(reply) if reply.attr("ok") == Some("true") => None,
                                Ok(reply) => Some(
                                    reply
                                        .attr("error")
                                        .unwrap_or("the machine refused")
                                        .to_owned(),
                                ),
                                Err(e) => Some(e.to_string()),
                            };
                            serde_json::json!({"fingerprint": fp, "ok": error.is_none(), "error": error})
                        })
                    })
                    .collect();
                out.extend(
                    hs.into_iter()
                        .map(|h| h.join().unwrap_or(serde_json::Value::Null)),
                );
            }
            out
        });
        let ok = results.iter().filter(|r| r["ok"] == true).count();
        self.log(&format!(
            "panel: {} setting(s) sent to {} machine(s), {ok} took them",
            attrs.len(),
            to.len()
        ));
        Ok(serde_json::json!({ "results": results }))
    }
}

/// The most machines sent settings at once, a thread each; more go in turn.
const SEND_AT_ONCE: usize = 64;

/// A JSON list's strings.
fn strings(v: &serde_json::Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
