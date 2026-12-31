//! What was on air and what ran as the last run ended, where this run doesn't bring it back by
//! itself: it is turned off (the `recordings` command's `back_on_air` and `start_again`, or
//! `crash_within` zero), or ended too long ago or too often. The host is told by one event and
//! by the state's `was_running`, and asks its user: `put_back` does what would have been done
//! by itself, `put_back_cancel` forgets it, all or a part. What is started by hand is no longer
//! in it, the rest stays, for as long as what comes back by itself is tried, counted from when it
//! was offered first: it is kept in the two files too, and offered again, as it was, by a run
//! that follows a crash. (The addresses in it are nowhere but there.)

use super::super::kept_program::{Lost, lost_json};
use super::*;

/// Why something isn't brought back: it is turned off.
pub(in crate::service) const OFF: &str = "off";
/// It ended longer ago than what comes back.
pub(in crate::service) const TOO_LONG_AGO: &str = "too_long_ago";
/// The last starts each ended soon after they brought it back.
pub(in crate::service) const TOO_OFTEN: &str = "too_often";

/// How long the host is offered what doesn't come back `within` that time.
pub(in crate::service) fn offered_for(within: Duration) -> Duration {
    match within.is_zero() {
        true => OFFERED_FOR,
        false => within,
    }
}

/// `what` a file keeps, with what is `offered` to the host beside it.
pub(super) fn with_offered(what: Option<Value>, offered: Option<Value>) -> Option<Value> {
    let Some(offered) = offered else {
        return what;
    };
    let mut what = what.unwrap_or_else(|| json!({}));
    what[OFFERED] = offered;
    Some(what)
}

/// Since when something is offered, over all the runs it is.
#[derive(Clone, Copy)]
pub(super) struct Since {
    /// Unix seconds, as its file has it.
    at: u64,
    /// How long it had been as this run began.
    before: Duration,
}

impl Since {
    /// From this start on.
    pub(super) fn now(now: u64) -> Since {
        Since {
            at: now,
            before: Duration::ZERO,
        }
    }

    /// As a file has it, at the start.
    fn read(v: &Value, now: u64) -> Since {
        let at = v.as_u64().unwrap_or(now);
        Since {
            at,
            before: Duration::from_secs(now.saturating_sub(at)),
        }
    }

    /// Whether it has been `limit`, this run being there for `up`.
    fn is_over(self, up: Duration, limit: Duration) -> bool {
        self.before + up >= limit
    }

    /// For the file, by the clock as it is `now`: put right since the start, it says another
    /// time than the one counted from.
    fn kept_at(&mut self, now: u64, up: Duration) -> u64 {
        let at = now.saturating_sub((self.before + up).as_secs());
        if at.abs_diff(self.at) > SAY_AGAIN.as_secs() {
            self.at = at;
        }
        self.at
    }
}

/// A reason as a file has it.
fn why_in(v: &Value) -> &'static str {
    let mut known = [TOO_LONG_AGO, TOO_OFTEN].into_iter();
    known.find(|w| v == w).unwrap_or(OFF)
}

/// Whether more `was` on air than the mixes, whose buses come from their own file at every
/// start.
pub(in crate::service) fn more_than_mixes(was: &Value) -> bool {
    was["program"].is_string() || was["preview"].is_string() || was["ftb"] == true
}

/// What the host can put back.
#[derive(Clone, Default)]
pub(super) struct Offer {
    on_air: Option<WasOnAir>,
    runs: Vec<Ran>,
}

/// What was on air, as [`ON_AIR_FILE`] has it.
#[derive(Clone)]
struct WasOnAir {
    was: Value,
    why: &'static str,
    /// When it last was (Unix seconds), if that is known.
    at: Option<u64>,
    since: Since,
}

/// A stream or recording that ran, as [`RUNNING_FILE`] has it.
#[derive(Clone)]
struct Ran {
    id: u64,
    item: Value,
    why: &'static str,
    since: Since,
}

impl Offer {
    pub(super) fn is_empty(&self) -> bool {
        self.on_air.is_none() && self.runs.is_empty()
    }

    /// What has been offered for `limit` no longer is, this run being there for `up`; whether
    /// there was any.
    pub(super) fn end_old(&mut self, up: Duration, limit: Duration) -> bool {
        let on_air = self.on_air.take_if(|a| a.since.is_over(up, limit));
        let before = self.runs.len();
        self.runs.retain(|r| !r.since.is_over(up, limit));
        on_air.is_some() || self.runs.len() != before
    }

    /// What was on air, for [`ON_AIR_FILE`].
    pub(super) fn air_to_keep(&mut self, now: u64, up: Duration) -> Option<Value> {
        let a = self.on_air.as_mut()?;
        let since = a.since.kept_at(now, up);
        Some(json!({"was": a.was, "why": a.why, "ran_at": a.at, "since": since}))
    }

    /// The streams and recordings, for [`RUNNING_FILE`].
    pub(super) fn runs_to_keep(&mut self, now: u64, up: Duration) -> Option<Value> {
        let one = |r: &mut Ran| {
            let since = r.since.kept_at(now, up);
            json!({"item": r.item, "why": r.why, "since": since})
        };
        let all: Vec<Value> = self.runs.iter_mut().map(one).collect();
        (!all.is_empty()).then_some(Value::Array(all))
    }

    /// What `v` chooses of it, taken out: all without a choice; with one, what was on air
    /// when `on_air` is true, and the streams and recordings `runs` names (all of them with
    /// `on_air` false alone).
    fn take(&mut self, v: &Value) -> Result<Offer, String> {
        let air = match &v["on_air"] {
            Value::Null => None,
            on => Some(on.as_bool().ok_or("on_air: true or false")?),
        };
        let ids: Option<Vec<u64>> = match &v["runs"] {
            Value::Null => None,
            runs => {
                let runs = runs.as_array().ok_or("runs: a list of numbers")?;
                let runs: Option<Vec<u64>> = runs.iter().map(Value::as_u64).collect();
                Some(runs.ok_or("runs: a list of numbers")?)
            }
        };
        // (All looked at before any is taken.)
        if self.is_empty() {
            return Err("nothing waits to be put back".into());
        }
        if air == Some(true) && self.on_air.is_none() {
            return Err("on_air: nothing that was on air waits to be put back".into());
        }
        let mut named = ids.iter().flatten();
        if let Some(id) = named.find(|id| !self.runs.iter().any(|r| r.id == **id)) {
            return Err(format!("runs: {id} isn't one of was_running"));
        }
        let with_air = air.unwrap_or(ids.is_none());
        let (runs, left) = std::mem::take(&mut self.runs)
            .into_iter()
            .partition(|r| match &ids {
                Some(ids) => ids.contains(&r.id),
                None => air != Some(true),
            });
        self.runs = left;
        let on_air = if with_air { self.on_air.take() } else { None };
        Ok(Offer { on_air, runs })
    }
}

impl Runs {
    /// `item` isn't started again by itself, for the reason `why`: offered `since` then.
    pub(super) fn offer_one(&mut self, item: Value, why: &'static str, since: Since) {
        self.last_id += 1;
        self.offer.runs.push(Ran {
            id: self.last_id,
            item,
            why,
            since,
        });
    }

    /// `started`, started by hand, takes the place of the one most like it
    /// ([`takes_the_place`]), of those that wait and those offered: one at most, so of two
    /// recordings of the program the other is still there. The one that waited, and whether it
    /// was one offered.
    pub(super) fn replaced_by(&mut self, started: &Value) -> (Option<Waiting>, bool) {
        let waiting = self.waiting.iter().map(|w| (w.id, &w.item));
        let all = waiting.chain(self.offer.runs.iter().map(|r| (r.id, &r.item)));
        let ranked = all.filter_map(|(id, item)| Some((takes_the_place(started, item)?, id)));
        let Some((_, id)) = ranked.min() else {
            return (None, false);
        };
        let before = self.offer.runs.len();
        self.offer.runs.retain(|r| r.id != id);
        (self.let_go(id), self.offer.runs.len() != before)
    }
}

/// Whether what is on air `now` is what `was`: its program; without one its preview, else the
/// fade.
fn is_on_air(was: &Value, now: &Value) -> bool {
    match ["program", "preview"].iter().find(|b| was[**b].is_string()) {
        Some(bus) => now[*bus] == was[*bus],
        None => now["ftb"] == true,
    }
}

/// When it last ran, for the host.
fn time(at: Option<u64>) -> Option<String> {
    at.map(|s| idn_common::epoch::rfc3339_text(Duration::from_secs(s), 0))
}

impl Service {
    /// What `was` on air, last `at`, isn't put back by itself, for the reason `why`. What an
    /// earlier run offered goes for it only if it has a program: a black one after a crash isn't
    /// what the host wants back.
    pub(in crate::service) fn offer_on_air(&self, was: Value, at: Option<u64>, why: &'static str) {
        {
            let mut runs = self.back.runs.lock_ok();
            let on_air = &mut runs.offer.on_air;
            if was["program"].is_string() || on_air.is_none() && more_than_mixes(&was) {
                let since = Since::now(idn_common::epoch::secs());
                *on_air = Some(WasOnAir {
                    was,
                    why,
                    at,
                    since,
                });
            }
        }
        // (At once: this start may crash too.)
        self.save_on_air(&self.sw.on_air_to_keep());
    }

    /// What was on air as the last run `offered` it is again, but for one offered for `limit`
    /// already; whether it is.
    pub(in crate::service) fn offer_on_air_again(
        &self,
        offered: &Value,
        now: u64,
        limit: Duration,
    ) -> bool {
        let since = Since::read(&offered["since"], now);
        let is = more_than_mixes(&offered["was"]) && !since.is_over(Duration::ZERO, limit);
        if is {
            self.back.runs.lock_ok().offer.on_air = Some(WasOnAir {
                was: offered["was"].clone(),
                why: why_in(&offered["why"]),
                at: offered["ran_at"].as_u64(),
                since,
            });
        }
        is
    }

    /// As [`offer_on_air_again`](Self::offer_on_air_again), the streams and recordings.
    pub(super) fn offer_runs_again(&self, offered: &Value, now: u64, limit: Duration) {
        let mut runs = self.back.runs.lock_ok();
        for r in offered.as_array().into_iter().flatten() {
            let since = Since::read(&r["since"], now);
            if r["item"]["body"].is_object() && !since.is_over(Duration::ZERO, limit) {
                runs.offer_one(r["item"].clone(), why_in(&r["why"]), since);
            }
        }
    }

    /// Both files, once what is offered has changed.
    pub(super) fn save_offered(&self) {
        self.save_running();
        self.save_on_air(&self.sw.on_air_to_keep());
    }

    /// What is `on` air now: what was is no longer offered when that is it (its preview and
    /// the rest with it; the streams and recordings still are).
    pub(super) fn on_air_by_hand(&self, on: Option<&Value>) {
        let Some(on) = on else {
            return;
        };
        let it_is = {
            let mut runs = self.back.runs.lock_ok();
            let was = &mut runs.offer.on_air;
            was.take_if(|a| is_on_air(&a.was, on)).is_some()
        };
        if it_is {
            self.show_changed();
        }
    }

    /// What isn't brought back by itself, for the state and its event; null: nothing. No
    /// address of a stream is in it.
    pub(in crate::service) fn was_running(&self) -> Value {
        let offer = self.back.runs.lock_ok().offer.clone();
        if offer.is_empty() {
            return Value::Null;
        }
        let on_air = offer.on_air.map(|a| self.was_on_air(&a));
        let runs: Vec<Value> = offer.runs.iter().map(|r| self.ran(r)).collect();
        json!({"on_air": on_air, "runs": runs})
    }

    fn was_on_air(&self, a: &WasOnAir) -> Value {
        let was = &a.was;
        let mut missing = Vec::new();
        let mut find = |mix: Option<&str>, bus: &str| {
            let of = mix.map_or(was, |m| &was["mixes"][m]);
            let found = self.find_bus(mix, of[bus].as_str()?);
            found
                .map_err(|e| missing.push(Lost::new(mix, bus, e)))
                .ok()
                .map(|(_, id)| id)
        };
        let (program, preview) = (find(None, "program"), find(None, "preview"));
        let mut mixes = Vec::new();
        for (name, _) in was["mixes"].as_object().into_iter().flatten() {
            let name = name.as_str();
            let (program, preview) = (find(Some(name), "program"), find(Some(name), "preview"));
            mixes.push(json!({"name": name, "program": program, "preview": preview}));
        }
        json!({"program": program, "label": program.map(|id| self.label_of(id)),
            "preview": preview, "ftb": was["ftb"] == true, "mixes": mixes,
            "missing": lost_json(&missing), "why": a.why, "last_running": time(a.at)})
    }

    fn ran(&self, r: &Ran) -> Value {
        let item = &r.item;
        let stream = item["body"]["url"].as_str().is_some_and(|u| !u.is_empty());
        let (body, error) = match self.body_of(item) {
            Ok(body) => (body, None),
            Err(e) => (Value::Null, Some(e)),
        };
        // (A stream not of a saved destination: only `put_back` starts it, its address is
        // not to be shown.)
        let start = match item["saved"].as_str() {
            _ if error.is_some() => Value::Null,
            Some(saved) => json!({"command": "go_live", "body": {"ids": [saved]}}),
            None if stream => Value::Null,
            None => {
                let mut start = json!({"command": item["cmd"], "body": body});
                hide_addresses(&mut start);
                start
            }
        };
        json!({"run": r.id, "kind": if stream { "stream" } else { "recording" },
            "name": self.item_name(item), "saved": item["saved"],
            "paused": item["paused"] == true, "start": start, "error": error,
            "why": r.why, "last_running": time(item["ran_at"].as_u64())})
    }

    /// Says once, at the start, what isn't brought back by itself.
    pub(in crate::service) fn tell_was_running(&self) {
        let list = self.was_running();
        if list.is_null() {
            return;
        }
        let mut names = Vec::new();
        let mut whys = Vec::new();
        let on_air = &list["on_air"];
        if on_air.is_object() {
            names.push(match on_air["label"].as_str() {
                Some(label) => format!("{label} on program"),
                None => "what was on air".to_owned(),
            });
            whys.push(&on_air["why"]);
        }
        for r in list["runs"].as_array().into_iter().flatten() {
            names.push(r["name"].as_str().unwrap_or("").to_owned());
            whys.push(&r["why"]);
        }
        let level = match whys.iter().all(|w| **w == TOO_LONG_AGO) {
            true => "info",
            false => "warning",
        };
        let text = format!(
            "not brought back after the restart: {} (put_back does it, put_back_cancel lets it go)",
            names.join(", ")
        );
        idn_open_protocol::log::log(&format!("switcher: {text}"));
        self.events.emit("was_running", level, &text, list);
    }

    /// `put_back {on_air?, runs?}`: what isn't brought back by itself is, as it would have
    /// been: what was on air at once, the streams and recordings started from now on, each told
    /// by its event. What isn't chosen ([`Offer::take`]) is still offered.
    pub(in crate::service) fn put_back(&self, v: &Value) -> Result<Value, String> {
        let (on_air, waiting) = {
            // (One lock: what starts them again ends only with neither here.)
            let mut runs = self.back.runs.lock_ok();
            let chosen = runs.offer.take(v)?;
            let asked = Some(Instant::now());
            let ids: Vec<u64> = chosen.runs.iter().map(|r| r.id).collect();
            let wait = |r: Ran| Waiting {
                id: r.id,
                item: r.item,
                next: None,
                error: None,
                asked,
            };
            runs.waiting.extend(chosen.runs.into_iter().map(wait));
            (chosen.on_air, ids)
        };
        self.save_running();
        let on_air = on_air.map(|a| {
            let put = self.put_on_air(&a.was);
            self.tell_on_air(&a.was, &put, true);
            // (Until here its file had it as offered.)
            self.save_on_air(&self.sw.on_air_to_keep());
            let label = put.program().map(|id| self.label_of(id));
            put.to_json(label.as_deref())
        });
        self.show_changed();
        Ok(json!({"on_air": on_air, "waiting": waiting}))
    }

    /// `put_back_cancel {on_air?, runs?}`: it isn't put back, all of it or what is chosen as
    /// for [`put_back`](Self::put_back).
    pub(in crate::service) fn put_back_cancel(&self, v: &Value) -> Result<Value, String> {
        self.back.runs.lock_ok().offer.take(v)?;
        self.save_offered();
        self.show_changed();
        Ok(json!({}))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        LONG, buses, changed, cmd, crash, ended, events, on, stop, with_scenes,
    };
    use super::*;
    use crate::service::state_schema::undeclared;
    use crate::service::tests::small_service;
    use idn_common::testing::TempDir;
    use std::path::Path;

    /// The numbers of the streams and recordings listed.
    fn listed(svc: &Service) -> Vec<u64> {
        let state = svc.was_running();
        let runs = state["runs"].as_array().into_iter().flatten();
        runs.map(|r| r["run"].as_u64().unwrap()).collect()
    }

    /// The next service in `dir`, `items` having run as the last one crashed.
    fn after_running(dir: &Path, items: Value) -> Arc<Service> {
        let at = idn_common::epoch::secs();
        let ran = json!({"v": FORM, "at": at, "returns": 0, "items": items});
        std::fs::write(dir.join(RUNNING_FILE), ran.to_string()).unwrap();
        small_service(dir)
    }

    /// With the setting off, kept between runs, the program stays black after a crash; one
    /// event and the state say what was on air. `put_back` puts it there as the return by
    /// itself does, and once only; put there by hand, it is no longer listed either.
    #[test]
    fn what_was_on_air_is_listed_with_the_setting_off() {
        let dir = TempDir::new("switcher-offer-air");
        let svc = with_scenes(&dir);
        assert!(svc.state()["was_running"].is_null());
        cmd(&svc, "recordings", json!({"back_on_air": false}));
        let svc = crash(svc, &dir);
        let st = svc.state();
        assert_eq!(buses(&svc, &st), on("", ""));
        assert!(events(&svc, "back_on_air").is_empty());
        let told = events(&svc, "was_running");
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0]["text"].as_str().unwrap().contains("A on program"));
        let was = &st["was_running"]["on_air"];
        assert_eq!(*was, told[0]["on_air"]);
        assert_eq!(buses(&svc, was), on("A", "B"));
        assert_eq!((&was["label"], &was["why"]), (&json!("A"), &json!(OFF)));
        assert_eq!(was["mixes"][0]["name"], "Side");
        assert_eq!(buses(&svc, &was["mixes"][0]), on("B", "A"));
        assert_eq!(was["missing"], json!([]));
        let at = was["last_running"].as_str().unwrap();
        let at = idn_common::epoch::rfc3339(at).unwrap();
        assert!(idn_common::epoch::secs().abs_diff(at) < 120, "{was}");
        assert_eq!(undeclared(&st), Ok(Vec::new()));

        let back = cmd(&svc, "put_back", json!({}));
        assert_eq!(back["on_air"]["label"], "A");
        assert_eq!(back["waiting"], json!([]));
        assert_eq!(buses(&svc, &svc.state()), on("A", "B"));
        assert_eq!(events(&svc, "back_on_air").len(), 1);
        assert!(svc.state()["was_running"].is_null());
        assert!(svc.command("put_back", &json!({})).is_err());

        let svc = crash(svc, &dir);
        let was = svc.state()["was_running"]["on_air"].clone();
        cmd(&svc, "program", json!({"id": was["preview"]}));
        svc.save_on_air(&svc.sw.state_to_keep());
        assert!(svc.state()["was_running"].is_object(), "another input");
        cmd(&svc, "program", json!({"id": was["program"]}));
        svc.save_on_air(&svc.sw.state_to_keep());
        assert!(svc.state()["was_running"].is_null());
        stop(svc, &dir);
    }

    /// Also listed: what ended too long ago, and what ended again soon after each of the last
    /// starts, each with why; the program's input that is gone is `missing` there.
    #[test]
    fn what_ended_too_long_ago_or_too_often_is_listed() {
        let dir = TempDir::new("switcher-offer-why");
        let old = idn_common::epoch::secs() - 7200;
        let svc = ended(with_scenes(&dir), &dir, ON_AIR_FILE, |kept| {
            kept["at"] = json!(old);
        });
        let was = svc.state()["was_running"]["on_air"].clone();
        assert_eq!(
            (&was["label"], &was["why"]),
            (&json!("A"), &json!(TOO_LONG_AGO))
        );
        let at = idn_common::epoch::rfc3339(was["last_running"].as_str().unwrap());
        assert_eq!(at, Some(old));
        assert_eq!(events(&svc, "was_running")[0]["level"], "info");
        assert_eq!(events(&svc, "not_back_on_air").len(), 1);

        cmd(&svc, "put_back", json!({}));
        let svc = ended(svc, &dir, ON_AIR_FILE, |kept| {
            kept["returns"] = json!(MOST_RETURNS);
            kept["program"] = json!("gone");
        });
        let was = svc.state()["was_running"]["on_air"].clone();
        assert_eq!(
            (&was["program"], &was["why"]),
            (&Value::Null, &json!(TOO_OFTEN))
        );
        assert_eq!(was["missing"][0]["bus"], "program");
        assert_eq!(buses(&svc, &was).1, "B");
        // Put back, that is said as after a crash.
        cmd(&svc, "put_back", json!({}));
        let told = events(&svc, "not_back_on_air");
        assert_eq!(told.last().unwrap()["missing"][0]["bus"], "program");
        stop(svc, &dir);
    }

    /// The streams and recordings that ran are listed with the command that starts each, and
    /// no address: a stream of no saved destination has none. One started by hand leaves the
    /// others listed; the list goes with the last one, by the command, and after a while.
    #[test]
    fn what_ran_is_listed_without_its_addresses() {
        let dir = TempDir::new("switcher-offer-runs");
        let svc = small_service(&dir);
        cmd(&svc, "recordings", json!({"start_again": false}));
        stop(svc, &dir);
        let url = "rtmp://127.0.0.1:9/app/hush";
        let earlier = idn_common::epoch::secs() - 300;
        let items = json!([
            {"cmd": "stream_add", "body": {"url": url, "name": format!("To {url}")}},
            {"cmd": "stream_add", "saved": "d1", "body": {"url": format!("{url}2"), "name": "Church"}},
            {"cmd": "stream_add", "paused": true, "ran_at": earlier, "body": {"file": "take.mkv"}},
            {"cmd": "iso_add", "input": "gone", "body": {"file": "cam.mkv"}},
        ]);
        let svc = after_running(&dir, items.clone());
        let st = svc.state();
        assert!(st["was_running"]["on_air"].is_null());
        let runs = st["was_running"]["runs"].as_array().unwrap();
        let kinds: Vec<&str> = runs.iter().map(|r| r["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["stream", "stream", "recording", "recording"]);
        assert!(runs[0]["start"].is_null() && runs[0]["error"].is_null());
        let live = json!({"command": "go_live", "body": {"ids": ["d1"]}});
        assert_eq!(
            (&runs[1]["name"], &runs[1]["start"]),
            (&json!("Church"), &live)
        );
        let take = json!({"command": "stream_add", "body": {"file": "take.mkv"}});
        assert_eq!(
            (&runs[2]["paused"], &runs[2]["start"]),
            (&json!(true), &take)
        );
        let at = idn_common::epoch::rfc3339(runs[2]["last_running"].as_str().unwrap());
        assert_eq!(at, Some(earlier), "when it ran, not when it waited");
        assert_eq!(runs[3]["error"], "its input isn't here");
        assert!(runs.iter().all(|r| r["why"] == OFF));
        assert_eq!(undeclared(&st), Ok(Vec::new()));
        let told = events(&svc, "was_running");
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(!json!([st, told]).to_string().contains("hush"));

        let start = |url: &str| {
            let reply = json!({"id": 99});
            svc.note_started("stream_add", &json!({ "url": url }), &reply, None);
        };
        let all = listed(&svc);
        start("rtmp://127.0.0.1:9/app/other");
        assert_eq!(listed(&svc), all, "another address");
        start(url);
        assert_eq!(listed(&svc), all[1..], "the others stay");
        start(&format!("{url}2"));
        let recording = |f: &str| {
            let reply = json!({"id": 99});
            svc.note_started("stream_add", &json!({ "file": f }), &reply, None);
        };
        recording("other.mkv");
        assert_eq!(listed(&svc), all[3..], "the program's recording");
        cmd(&svc, "put_back_cancel", json!({ "runs": [all[3]] }));
        assert!(svc.state()["was_running"].is_null(), "none left");
        stop(svc, &dir);

        let svc = after_running(&dir, items.clone());
        cmd(&svc, "put_back_cancel", json!({}));
        assert!(svc.state()["was_running"].is_null());
        assert!(svc.command("put_back_cancel", &json!({})).is_err());
        stop(svc, &dir);

        let svc = after_running(&dir, items);
        assert!(svc.start_again(Instant::now(), LONG), "still listed");
        assert!(!svc.start_again(Instant::now() + LONG, LONG));
        assert!(svc.state()["was_running"].is_null());
        stop(svc, &dir);
    }

    /// `put_back` with one chosen starts that one with the setting off too, tried as one that
    /// comes back by itself is and for as long from then on; the other stays listed, for the
    /// next `put_back`. One that isn't listed is refused, and changes nothing.
    #[test]
    fn one_chosen_is_started_with_the_setting_off() {
        let dir = TempDir::new("switcher-offer-one");
        let svc = small_service(&dir);
        cmd(&svc, "recordings", json!({"start_again": false}));
        stop(svc, &dir);
        // (Neither can be started: their mix isn't here.)
        let item = |k: &str| {
            json!({"cmd": "stream_add", "mix": "Side",
                "body": {"url": format!("rtmp://127.0.0.1:9/app/{k}"), "name": k}})
        };
        let svc = after_running(&dir, json!([item("One"), item("Two")]));
        let runs = svc.state()["was_running"]["runs"].clone();
        assert!(svc.command("put_back", &json!({"runs": [77]})).is_err());
        let two = &runs[1]["run"];
        let back = cmd(&svc, "put_back", json!({ "runs": [two] }));
        assert_eq!(back, json!({"on_air": null, "waiting": [two]}));
        assert_eq!(json!(listed(&svc)), json!([runs[0]["run"]]));
        assert!(svc.command("put_back", &json!({ "runs": [two] })).is_err());
        assert!(svc.command("put_back", &json!({"on_air": true})).is_err());
        let now = Instant::now();
        assert!(svc.start_again(now, LONG));
        // (Its thread may be the one that tried it.)
        idn_common::testing::wait_for("its problem", Duration::from_secs(20), || {
            !svc.not_started_again().is_empty()
        });
        let failed = svc.not_started_again();
        assert_eq!(failed.len(), 1);
        assert_eq!(
            (&failed[0]["name"], &failed[0]["waiting"]),
            (&json!("Two"), two)
        );
        let back = cmd(&svc, "put_back", json!({"on_air": false}));
        assert_eq!(back["waiting"], json!([runs[0]["run"]]), "all that is left");
        assert!(svc.state()["was_running"].is_null());
        assert!(
            !svc.start_again(Instant::now() + LONG, LONG),
            "both given up"
        );
        assert!(svc.not_started_again().is_empty());
        stop(svc, &dir);
    }

    /// What was on air and what ran are chosen apart: the program put back, by the command or
    /// by hand, leaves the stream listed, and the stream chosen leaves what was on air.
    #[test]
    fn what_was_on_air_and_what_ran_go_apart() {
        let dir = TempDir::new("switcher-offer-apart");
        let svc = with_scenes(&dir);
        let off = json!({"back_on_air": false, "start_again": false});
        cmd(&svc, "recordings", off);
        // (It can't be started: its mix isn't here.)
        let item = json!({"cmd": "stream_add", "mix": "Gone",
            "body": {"url": "rtmp://127.0.0.1:9/app/k"}});
        let again = |svc: Arc<Service>| {
            svc.save_on_air(&svc.sw.state_to_keep());
            svc.back.signalled(false);
            assert!(svc.stop(Duration::from_secs(5)), "it ended");
            after_running(&dir, json!([item]))
        };
        let shown = |svc: &Service| {
            let list = svc.was_running();
            (list["on_air"].is_object(), listed(svc).len())
        };
        let svc = again(svc);
        assert_eq!(shown(&svc), (true, 1));
        cmd(&svc, "put_back", json!({"on_air": true}));
        assert_eq!(buses(&svc, &svc.state()), on("A", "B"));
        assert_eq!(shown(&svc), (false, 1));
        cmd(&svc, "put_back_cancel", json!({}));

        let svc = again(svc);
        let program = svc.was_running()["on_air"]["program"].clone();
        cmd(&svc, "program", json!({ "id": program }));
        svc.save_on_air(&svc.sw.state_to_keep());
        assert_eq!(shown(&svc), (false, 1), "by hand");
        cmd(&svc, "put_back_cancel", json!({}));

        let svc = again(svc);
        let runs = listed(&svc);
        cmd(&svc, "put_back", json!({ "runs": runs }));
        assert_eq!(shown(&svc), (true, 0));
        assert_eq!(buses(&svc, &svc.state()).0, "", "not chosen");
        stop(svc, &dir);
    }

    /// The service ended with nobody asking for it, what it offers in its files.
    fn leave(svc: Arc<Service>) {
        svc.save_offered();
        svc.back.signalled(false);
        assert!(svc.stop(Duration::from_secs(5)), "it ended");
    }

    /// What a file keeps; null: there is none.
    fn file(dir: &Path, name: &str) -> Value {
        let kept = std::fs::read(dir.join(name)).ok();
        kept.map_or(Value::Null, |b| serde_json::from_slice(&b).unwrap())
    }

    /// The next service in `dir` after several that ended soon after their start, the last one
    /// `at` that time: A on program and one stream are offered. (The stream can't be started:
    /// its mix isn't here.)
    fn after_too_many(dir: &Path, at: u64) -> Arc<Service> {
        leave(with_scenes(dir));
        changed(&dir.join(ON_AIR_FILE), |kept| {
            kept["at"] = json!(at);
            kept["returns"] = json!(MOST_RETURNS);
        });
        let item = json!({"cmd": "stream_add", "mix": "Gone",
            "body": {"url": "rtmp://127.0.0.1:9/app/hush", "name": "Church"}});
        let ran = json!({"v": FORM, "at": at, "returns": MOST_RETURNS, "items": [item]});
        std::fs::write(dir.join(RUNNING_FILE), ran.to_string()).unwrap();
        small_service(dir)
    }

    /// Of what is listed, what is the same in every run: each one's name, why, and when it ran.
    fn told(svc: &Service) -> Vec<[Value; 3]> {
        let list = svc.was_running();
        let of = |v: &Value, name: &str| ["why", "last_running", name].map(|k| v[k].clone());
        let air = list["on_air"]
            .is_object()
            .then(|| of(&list["on_air"], "label"));
        let runs = list["runs"].as_array().into_iter().flatten();
        air.into_iter().chain(runs.map(|r| of(r, "name"))).collect()
    }

    /// What is offered after several crashes in a row is again after the next ones, with why
    /// and when it ran as at first, and nothing of it comes back by itself, though both
    /// settings are on; nor does the switcher say that it is back on air. Put back, it is in the
    /// files as what is there now.
    #[test]
    fn what_is_offered_is_again_after_the_next_crash() {
        let dir = TempDir::new("switcher-offer-again");
        let at = idn_common::epoch::secs() - 300;
        let mut svc = after_too_many(&dir, at);
        let first = told(&svc);
        let when = time(Some(at));
        let one = |name: &str| [json!(TOO_OFTEN), json!(when), json!(name)];
        assert_eq!(first, [one("A"), one("Church")]);
        let since = file(&dir, ON_AIR_FILE)["offered"]["since"].clone();
        assert!(since.is_u64(), "kept at once");
        for _ in 0..=MOST_RETURNS {
            leave(svc);
            svc = small_service(&dir);
            assert_eq!(told(&svc), first);
            assert_eq!(file(&dir, ON_AIR_FILE)["offered"]["since"], since);
            assert_eq!(buses(&svc, &svc.state()), on("", ""));
            assert!(svc.back.runs.lock_ok().waiting.is_empty());
            for event in ["back_on_air", "not_back_on_air"] {
                assert!(events(&svc, event).is_empty(), "{event}");
            }
            assert_eq!(events(&svc, "was_running").len(), 1);
            let shown = json!([svc.state(), events(&svc, "was_running")]);
            assert!(!shown.to_string().contains("hush"));
        }
        cmd(&svc, "put_back", json!({}));
        let (air, ran) = (file(&dir, ON_AIR_FILE), file(&dir, RUNNING_FILE));
        assert!(air["offered"].is_null() && air["program"].is_string());
        assert!(ran["offered"].is_null());
        assert_eq!(ran["items"][0]["body"]["name"], "Church");
        stop(svc, &dir);
    }

    /// Cancelled, a part or all, it is gone from the files and from the next run. A restart of
    /// the switcher's own hands on what is offered.
    #[test]
    fn what_is_cancelled_is_not_offered_again() {
        let dir = TempDir::new("switcher-offer-cancelled");
        let svc = after_too_many(&dir, idn_common::epoch::secs() - 300);
        let first = told(&svc);
        svc.back.end_running();
        let on_air = super::super::super::kept_program::on_air(&svc.sw.state_to_keep());
        svc.back.hand_on_air(on_air);
        assert!(svc.stop(Duration::from_secs(5)), "it ended");
        let svc = small_service(&dir);
        assert_eq!(told(&svc), first, "after its own restart");

        cmd(&svc, "put_back_cancel", json!({"on_air": true}));
        assert!(file(&dir, ON_AIR_FILE)["offered"].is_null());
        leave(svc);
        let svc = small_service(&dir);
        assert_eq!(told(&svc), first[1..]);
        cmd(&svc, "put_back_cancel", json!({}));
        assert!(!dir.join(RUNNING_FILE).exists());
        leave(svc);
        let svc = small_service(&dir);
        assert!(svc.was_running().is_null());
        assert!(events(&svc, "was_running").is_empty());
        stop(svc, &dir);
    }

    /// On pretend time: how long it is offered is counted from the first time, over the runs;
    /// then it is gone, in a run or at the start of one, from the files too.
    #[test]
    fn what_was_offered_too_long_ago_is_gone() {
        let ago = |s: u64| json!(idn_common::epoch::secs() - s);
        let offered_since = |dir: &Path, s: u64| {
            changed(&dir.join(ON_AIR_FILE), |kept| {
                kept["offered"]["since"] = ago(s);
            });
            changed(&dir.join(RUNNING_FILE), |kept| {
                kept["offered"][0]["since"] = ago(s);
            });
        };
        let over = |svc: &Service, dir: &Path| {
            assert!(svc.was_running().is_null());
            assert!(!dir.join(RUNNING_FILE).exists());
            svc.save_offered();
            assert!(file(dir, ON_AIR_FILE)["offered"].is_null());
        };
        let dir = TempDir::new("switcher-offer-over");
        leave(after_too_many(&dir, idn_common::epoch::secs() - 300));
        offered_since(&dir, 400);
        let svc = small_service(&dir);
        let now = Instant::now();
        assert!(svc.start_again(now, LONG));
        assert_eq!(told(&svc).len(), 2);
        assert!(!svc.start_again(now + Duration::from_secs(200), LONG));
        over(&svc, &dir);
        stop(svc, &dir);

        let dir = TempDir::new("switcher-offer-over-start");
        leave(after_too_many(&dir, idn_common::epoch::secs() - 300));
        offered_since(&dir, LONG.as_secs());
        let svc = small_service(&dir);
        over(&svc, &dir);
        stop(svc, &dir);
    }
}
