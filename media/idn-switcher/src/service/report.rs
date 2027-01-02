//! The state the service reports (`GET /api/v1/state`), with its CPU and GPU use.

use super::*;

impl Service {
    /// This program's GPU use since the last look (at most every 500 ms), % of the
    /// busiest engine; `None` without the system's per-process GPU accounting.
    pub(super) fn gpu_percent(&self) -> Option<f64> {
        let mut g = self.gpu_seen.lock_ok();
        if g.0
            .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
        {
            return g.1;
        }
        let p = g.2.percent().map(|p| (p * 10.0).round() / 10.0);
        (g.0, g.1) = (Some(Instant::now()), p);
        p
    }

    /// This program's CPU use since the last call (at most every 500 ms), % of one core.
    pub(super) fn cpu_percent(&self) -> f64 {
        let mut last = self.cpu_seen.lock_ok();
        let (now, used) = (Instant::now(), idn_open_protocol::process_cpu_time());
        if let Some((at, _, pct)) = *last
            && now.duration_since(at) < Duration::from_millis(500)
        {
            return pct;
        }
        let pct = match *last {
            Some((at, before, _)) => {
                let wall = now.duration_since(at).as_secs_f64().max(1e-3);
                (used.saturating_sub(before).as_secs_f64() / wall * 1000.0).round() / 10.0
            }
            None => 0.0,
        };
        *last = Some((now, used, pct));
        pct
    }

    /// The whole state (`GET /api/v1/state`): the engine's, the streams', media's,
    /// the show's, setups' and undo's.
    pub fn state(&self) -> Value {
        // The count the long poll compares with ([`Self::quick_version`]): the engine's
        // version (the timers' seconds count), the show's changes and the streams'. Taken
        // before the rest is read: what changes meanwhile is a newer version. (Without the
        // streams', every poll was answered at once after the first stream or recording.)
        let version = self.quick_version();
        let mut s = self.sw.state();
        s["version"] = json!(version);
        s["streams"] = self.streams.state();
        s["recordings_place"] = json!(self.streams.recordings_place());
        s["recordings_dir"] = json!(self.streams.recordings_dir().to_string_lossy());
        s["recordings"] = json!(*self.streams.settings.lock_ok());
        // What ran before a crash and isn't brought back by itself.
        s["was_running"] = self.was_running();
        // This program's CPU use since the last look, % of one core (a client UI's footer).
        s["cpu_percent"] = json!(self.cpu_percent());
        // Its GPU use since the last look, % of the busiest engine (null: not known here).
        s["gpu_percent"] = json!(self.gpu_percent());
        // The format from the next start, when another (`format`).
        s["format_next"] = json!(self.format_next());
        // Saved destinations, without their keys ("Go live" with the ticked ones).
        s["destinations"] = self.destinations_state();
        // Encoders running for the streams and recordings (each ISO and mix has its own), and
        // who shares which.
        #[cfg(feature = "ffmpeg")]
        {
            let encoders = self.streams.encoders();
            s["encodes"] = json!(encoders.len());
            s["encoders"] = json!(encoders);
        }
        s["starters"] = starters_list(STARTERS);
        // (Before the problems: a file that can't be read is one.)
        s["media"] = self.media.state();
        #[cfg(feature = "ffmpeg")]
        {
            s["clip_node_away"] = json!(self.media.files.clips.when_node_away().name());
            // Those whose player's pictures come unencrypted now.
            for (id, entry) in s["media"].as_object_mut().into_iter().flatten() {
                if id
                    .parse::<u32>()
                    .is_ok_and(|id| self.sw.taken_unencrypted(id))
                {
                    entry["unencrypted"] = json!(true);
                }
            }
        }
        // What is wrong now (§S.37).
        s["problems"] = Value::Array(self.problems_of(&s));
        s["screens"] = self.displays.status();
        {
            let log = self.undo.lock_ok();
            s["setups"] = json!({
                "list": *self.setups(),
                "current": *self.setup_current(),
            });
            s["undo"] = json!({
                "back": log.back.last().map(|x| x.what.clone()),
                "forward": log.forward.last().map(|x| x.what.clone()),
            });
        }
        {
            let mut r = self.show.lock_ok();
            let mut status = r.status();
            status["error"] = json!(
                self.show_errors
                    .lock_ok()
                    .list
                    .iter()
                    .map(|(k, e)| format!(
                        "{}. {}: {e}",
                        k + 1,
                        r.show.cues.get(*k).map_or("", |c| c.name.as_str())
                    ))
                    .collect::<Vec<_>>()
                    .join(" · ")
            );
            status["saved"] = json!(*self.show_names());
            status["planning_center"] = json!(*self.has_pco());
            // The desks a cue can recall a scene on, by name (§S.27).
            status["desks"] = self
                .sw
                .desks()
                .into_iter()
                .map(|(name, heard)| json!({"name": name, "heard": heard}))
                .collect();
            status["show"] = r.show.to_json();
            // (Its cues' addresses without their passwords and stream keys, as the inputs'.)
            hide_addresses(&mut status);
            s["show"] = status;
            // IDN Data's feeds on the network, for a title's data (§S.20).
            s["data_feeds"] = json!(self.sw.data_feeds());
            // The other sources, for an input's Add: not this switcher's own outputs.
            let own = self.sw.own_names();
            s["network_sources"] = json!(
                self.sw
                    .network_sources()
                    .into_iter()
                    .filter(|(n, _)| !rules::own_source(n, &own))
                    .map(|(n, by)| json!({"name": n, "found_by": by.name()}))
                    .collect::<Vec<_>>()
            );
            // The show's version, for `show_set`'s and the cue edits' `if_version`.
            s["show"]["version"] = json!(r.version());
        }
        self.state_extras(&mut s);
        s
    }

    /// What the state adds to the engine's and the streams': each title's summary, why an
    /// input still to be made isn't here, each virtual shot's crop, each stream's kind and
    /// sent-rate history.
    pub(super) fn state_extras(&self, s: &mut Value) {
        let (w, h) = (
            s["format"]["width"].as_u64().unwrap_or(16) as usize,
            s["format"]["height"].as_u64().unwrap_or(9) as usize,
        );
        let sizes: std::collections::BTreeMap<u64, (usize, usize)> = s["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| {
                Some((
                    i["id"].as_u64()?,
                    (
                        i["width"].as_u64().unwrap_or(0) as usize,
                        i["height"].as_u64().unwrap_or(0) as usize,
                    ),
                ))
            })
            .collect();
        let waiting = self.unrestored.lock_ok().clone();
        for i in s["inputs"].as_array_mut().into_iter().flatten() {
            let id = i["id"].as_u64();
            if let Some(why) = i.pointer_mut("/source/waiting")
                && let Some(u) = waiting.iter().find(|u| Some(u64::from(u.id)) == id)
            {
                *why = json!(u.error);
            }
            if i["source"]["title"].is_object() {
                i["summary"] = json!(rules::title_summary(&i["source"]["title"]));
            }
            // (Looked up, not indexed: indexing would add `"virtual": null` to each.)
            if let Some(vs) = i.pointer_mut("/source/virtual").filter(|v| v.is_object()) {
                let (sw, sh) = vs["input"]
                    .as_u64()
                    .and_then(|id| sizes.get(&id).copied())
                    .unwrap_or((0, 0));
                vs["crop"] = rules::shot_crop(&vs["view"], sw, sh, w, h);
                vs["to_crop"] = rules::shot_crop(&vs["to"], sw, sh, w, h);
            }
        }
        let history = self.streams.history.lock_ok();
        for d in s["streams"].as_array_mut().into_iter().flatten() {
            let h = d["id"].as_u64().and_then(|id| history.get(&id));
            d["sent_history"] = h.map_or(json!([]), |h| {
                h.iter()
                    .map(|(at, kbps)| json!({"at": at, "kbps": kbps}))
                    .collect()
            });
        }
    }
}
