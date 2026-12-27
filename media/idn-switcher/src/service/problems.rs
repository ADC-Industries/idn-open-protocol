//! Failure states as typed events (§S.37, idn-node.md §N.41): each second the switcher's
//! state is compared with the last one, and what changed for the worse (or back) is an
//! event on the push channel (`{"type": "event", "event", …}`) and, rate-limited, a line in
//! the Site Manager's log through the Node; what is wrong now is the state's `problems`.
//!
//! - Inputs (network sources in use): `lost` (with `reason` and `cause`), `reconnecting`
//!   (each new `attempt`), `recovered`, `other_site` (the source belongs to another site),
//!   `gone` (no longer listed on the network for 10 s), `renamed` (listed again under
//!   another name at the same address), `format_mismatch` (its size or frame rate isn't
//!   the program's).
//! - Delays: `delay_short` (an input's picture delay cut short by the most held, §S.28:
//!   `by` `pictures` or `memory`, the hold asked for and reached), the same with `over`.
//! - Pictures: `gpu_read_failed` (a problem only): an input's pictures, kept on the GPU,
//!   can't be read back from there; the last one read stays.
//! - Stream inputs: `stream_input_lost` (one that was received stopped coming for
//!   [`STREAM_IN_DOWN`]), the same with `over`; a problem of level `info` for one never
//!   received yet.
//! - Compositing: `gpu_failed` (a problem only): the GPU failed, the switcher composes on
//!   the CPU until the GPU, tried again after a while, composes again.
//! - PTZ: `camera_unreachable`, and the same with `over` once it answers.
//! - Sound: `desk_link_lost` (a desk whose feed is taken stopped answering), `desk_link`
//!   (back). `sound_card_lost` (a problem only): the program's or the monitor's sound card
//!   is away, and tried again.
//! - The saved program: `program_not_restored` (a problem only): its transition, a stinger
//!   or its sound waits for what isn't here; something else stands in for it.
//! - Setups: `setup_half_loaded` (a problem only): the switcher ended while it loaded one,
//!   so what is here is part of two; until one is loaded or saved.
//! - Settings: `setting_not_restored` (a problem only): an input's saved filters or other
//!   setting couldn't be given back (a LUT file that can't be read); kept as saved and
//!   tried again.
//! - Saved inputs: `input_not_restored` (a problem only): one that couldn't be made (at the
//!   start, or from a setup); kept in the saved inputs and tried again every 30 s, and
//!   once a Node is there. Not one that only waits for its sender.
//! - The switcher's own files: `state_not_saved` (a problem only): one couldn't be written
//!   (a full disk), so a restart brings back what was saved before; until it is saved.
//! - The service's threads: `thread_failed` (`part`: which): one stopped on an error and is
//!   started again, the same with `over` once it did its work.
//! - The engine: `overloaded` (`part` `compositor`: frames late; `encoder`: pictures
//!   skipped), the same with `over`.
//! - Streams and recordings (streams.rs): `stream_auth_expired`, `stream_failed`,
//!   `dropped_frames`. Problems only: `stream_trouble` (what its health alert said, while it
//!   lasts) and `disk_low` (a recording's disk almost full).
//! - The inputs' own recordings (give_way.rs): `iso_reduced` (they take fewer pictures, so
//!   that the program keeps up), `iso_restored` (a step back, `over` with the last).

use super::setups::setting_name;
use super::{Service, hide_in_text};
use idn_common::sync::LockOk as _;
use idn_web::problems::problem;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// A source not listed for this long is gone.
pub const GONE_AFTER: Duration = Duration::from_secs(10);
/// Late frames within a round (1 s) that make the compositor overloaded.
pub const LATE_PER_ROUND: u64 = 3;
/// Overloaded ends after this long without late frames or skipped pictures.
pub use idn_web::problems::CALM_AFTER;
/// A frame rate this far (as a share) from the program's is a mismatch.
pub const FPS_TOLERANCE: f64 = 0.15;

/// A stream input not received for this long is lost.
pub const STREAM_IN_DOWN: Duration = Duration::from_secs(5);

/// One event: its name, level, text and fields.
pub type Ev = (&'static str, &'static str, String, Value);

/// What a stream's error says, typed: `auth_expired` when the platform refused the
/// stream's key or login (an RTMP or SRT refusal, HTTP 401/403), else `None`.
pub fn stream_reason(error: &str) -> Option<&'static str> {
    let e = error.to_ascii_lowercase();
    const AUTH: &[&str] = &[
        "unauthorized",
        "unauthorised",
        "forbidden",
        "authentication",
        "auth failed",
        "not authorized",
        "access denied",
        "invalid stream key",
        "invalid key",
        "stream key",
        "badname",
        "badauth",
        "bad secret",
        "badsecret",
        "wrong passphrase",
    ];
    // A key or login that expired: not a timer or a connection that did.
    const EXPIRES: &[&str] = &[
        "token",
        "tokens",
        "key",
        "login",
        "password",
        "credential",
        "credentials",
    ];
    let words = || e.split(|c: char| !c.is_ascii_alphanumeric());
    let expired = words().any(|w| w == "expired") && words().any(|w| EXPIRES.contains(&w));
    // The HTTP codes only as numbers of their own: not inside a port, a size or a file's
    // name (Sunday_1403.mp4 was typed a refused key).
    let word = |b: Option<char>| b.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let code = |c: &str| {
        e.match_indices(c).any(|(i, _)| {
            !word(e[..i].chars().next_back()) && !word(e[i + c.len()..].chars().next())
        })
    };
    (expired || AUTH.iter().any(|k| e.contains(k)) || ["401", "403"].into_iter().any(code))
        .then_some("auth_expired")
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// The network inputs of a state, by id.
fn network_inputs(st: &Value) -> BTreeMap<u64, &Value> {
    st["inputs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["source"].get("network").is_some())
        .filter_map(|i| Some((i["id"].as_u64()?, i)))
        .collect()
}

fn label(i: &Value) -> String {
    match s(i, "label") {
        "" => i["source"]["network"].as_str().unwrap_or("").to_owned(),
        l => l.to_owned(),
    }
}

/// A camera input's reason it doesn't answer: a send that failed, or (VISCA) no reply to a
/// command within its timeout.
fn camera_error(i: &Value) -> Option<String> {
    let c = &i["camera"];
    c["error"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| (c["answering"] == false).then(|| "no reply".to_owned()))
}

/// An input's format against the program's: its size or frame rate differ. The size of one
/// asked for smaller (`small`: only the multiview shows it) isn't its source's, and says
/// nothing (a source of the program's size was told as another until it was used).
fn format_mismatch(i: &Value, st: &Value) -> Option<Value> {
    if i["connected"] != true {
        return None;
    }
    let (w, h) = (i["width"].as_u64()?, i["height"].as_u64()?);
    if w == 0 || h == 0 {
        return None;
    }
    let f = &st["format"];
    let (cw, ch) = (f["width"].as_u64()?, f["height"].as_u64()?);
    let fps = f["fps"]
        .as_array()
        .and_then(|a| Some(a.first()?.as_f64()? / a.get(1)?.as_f64()?.max(1.0)))?;
    let in_fps = i["fps"].as_f64().unwrap_or(0.0);
    let rate_off = in_fps > 0.0 && ((in_fps - fps).abs() / fps) > FPS_TOLERANCE;
    let size_off = (w, h) != (cw, ch) && i["small"] != true;
    (size_off || rate_off).then(|| {
        json!({"size": [w, h], "fps": in_fps, "program": {"size": [cw, ch], "fps": fps},
               "rate": rate_off})
    })
}

/// An input whose picture delay is cut short by the most held (§S.28): its text, and its
/// fields (the hold asked for and reached, ms; what cuts it; its held memory and the most).
fn delay_short(i: &Value) -> (String, Value) {
    let d = &i["delay"];
    let name = label(i);
    let by = d["cut_short"].as_str().unwrap_or("");
    let text = format!(
        "{name}: its picture delay is cut short, {} ms of {} ms (the most an input may hold: {})",
        d["reached_ms"].as_u64().unwrap_or(0),
        d["hold_ms"].as_u64().unwrap_or(0),
        match by {
            "pictures" => "300 pictures".to_owned(),
            _ => format!("{} MiB", d["held_mb_most"].as_f64().unwrap_or(0.0)),
        }
    );
    let f = json!({"input": i["id"], "label": name, "by": by,
                   "hold_ms": d["hold_ms"], "reached_ms": d["reached_ms"],
                   "held": d["held"], "held_mb": d["held_mb"],
                   "held_mb_most": d["held_mb_most"]});
    (text, f)
}

/// The events from one state to the next (inputs, cameras, the desks' feeds).
pub fn transitions(before: &Value, now: &Value) -> Vec<Ev> {
    let mut out: Vec<Ev> = Vec::new();
    let (b, n) = (network_inputs(before), network_inputs(now));
    for (id, i) in &n {
        let name = label(i);
        let was = b.get(id);
        let lost_now = i["lost"].as_str();
        let lost_before = was.and_then(|w| w["lost"].as_str());
        if let (Some(why), None) = (lost_now, lost_before) {
            let cause = idn_web::problems::loss_cause(why);
            out.push((
                "lost",
                "warning",
                format!("{name} lost: {why}"),
                json!({"input": id, "label": name, "reason": why, "cause": cause}),
            ));
            if cause == "other_site" {
                out.push((
                    "other_site",
                    "error",
                    format!("{name} belongs to another site"),
                    json!({"input": id, "label": name, "reason": why}),
                ));
            }
        }
        let attempts = i["attempts"].as_u64().unwrap_or(0);
        let attempts_before = was.and_then(|w| w["attempts"].as_u64()).unwrap_or(0);
        if lost_now.is_some() && attempts > attempts_before {
            out.push((
                "reconnecting",
                "info",
                format!("{name}: reconnecting (attempt {attempts})"),
                json!({"input": id, "label": name, "attempt": attempts, "reason": lost_now}),
            ));
        }
        if lost_before.is_some() && lost_now.is_none() && i["connected"] == true {
            out.push((
                "recovered",
                "ok",
                format!("{name} is back"),
                json!({"input": id, "label": name}),
            ));
        }
        let fm = format_mismatch(i, now);
        let fm_before = was.and_then(|w| format_mismatch(w, before));
        if let Some(f) = &fm
            && fm_before.as_ref().map(|x| (&x["size"], x["rate"].clone()))
                != Some((&f["size"], f["rate"].clone()))
        {
            let mut f = f.clone();
            f["input"] = json!(id);
            f["label"] = json!(name);
            out.push((
                "format_mismatch",
                if f["rate"] == true { "warning" } else { "info" },
                format!(
                    "{name} sends {}x{} at {:.2}/s; the program is {}x{} at {:.2}/s",
                    f["size"][0],
                    f["size"][1],
                    f["fps"].as_f64().unwrap_or(0.0),
                    f["program"]["size"][0],
                    f["program"]["size"][1],
                    f["program"]["fps"].as_f64().unwrap_or(0.0)
                ),
                f,
            ));
        }
    }
    // Inputs' picture delays cut short by the most held (§S.28), both ways.
    let shorts = |st: &Value| -> BTreeMap<u64, Value> {
        st["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["delay"]["cut_short"].is_string())
            .filter_map(|i| Some((i["id"].as_u64()?, i.clone())))
            .collect()
    };
    let (sb, sn) = (shorts(before), shorts(now));
    for (id, i) in &sn {
        if !sb.contains_key(id) {
            let (text, f) = delay_short(i);
            out.push(("delay_short", "warning", text, f));
        }
    }
    // (Not for an input removed meanwhile.)
    let still: BTreeSet<u64> = now["inputs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["id"].as_u64())
        .collect();
    for (id, i) in &sb {
        if !sn.contains_key(id) && still.contains(id) {
            let name = label(i);
            out.push((
                "delay_short",
                "ok",
                format!("{name}: its picture delay is held in full again"),
                json!({"input": id, "label": name, "over": true}),
            ));
        }
    }
    // PTZ cameras (§S.21): an error, or no reply to a command, is the camera not answering.
    let cams = |st: &Value| -> BTreeMap<u64, (String, Option<String>)> {
        st["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["camera"].is_object())
            .filter_map(|i| Some((i["id"].as_u64()?, (label(i), camera_error(i)))))
            .collect()
    };
    let (cb, cn) = (cams(before), cams(now));
    for (id, (name, err)) in &cn {
        let was = cb.get(id).and_then(|c| c.1.clone());
        match (err, was) {
            (Some(e), None) => out.push((
                "camera_unreachable",
                "warning",
                format!("{name}'s camera doesn't answer: {e}"),
                json!({"input": id, "label": name, "error": e}),
            )),
            (None, Some(_)) => out.push((
                "camera_unreachable",
                "ok",
                format!("{name}'s camera answers again"),
                json!({"input": id, "label": name, "over": true}),
            )),
            _ => {}
        }
    }
    // The desks' feeds (§S.26).
    let feeds = |st: &Value| -> BTreeMap<String, (String, bool)> {
        st["feeds"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| {
                (
                    s(f, "output").to_owned(),
                    (s(f, "desk").to_owned(), f["linked"] != false),
                )
            })
            .collect()
    };
    let (fb, fnow) = (feeds(before), feeds(now));
    for (out_name, (desk, linked)) in &fnow {
        let was = fb.get(out_name).map(|f| f.1);
        match (linked, was) {
            (false, Some(true) | None) => out.push((
                "desk_link_lost",
                "warning",
                format!("{out_name}: the desk {desk} doesn't answer (its sound feed)"),
                json!({"output": out_name, "desk": desk}),
            )),
            (true, Some(false)) => out.push((
                "desk_link",
                "ok",
                format!("{out_name}: the desk {desk} answers again"),
                json!({"output": out_name, "desk": desk, "over": true}),
            )),
            _ => {}
        }
    }
    out
}

/// What is wrong now in a state (the inputs, cameras and feeds; the service adds the
/// streams', the engine's load and the sources gone).
pub fn problems(st: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for (id, i) in network_inputs(st) {
        let name = label(i);
        if let Some(why) = i["lost"].as_str() {
            out.push(problem(
                "lost",
                "warning",
                &format!("{name} lost: {why}"),
                json!({"input": id, "label": name, "reason": why,
                       "cause": idn_web::problems::loss_cause(why),
                       "attempts": i["attempts"]}),
            ));
        }
        if let Some(f) = format_mismatch(i, st) {
            let mut f = f;
            f["input"] = json!(id);
            f["label"] = json!(name);
            out.push(problem(
                "format_mismatch",
                if f["rate"] == true { "warning" } else { "info" },
                &format!("{name}: not the program's format"),
                f,
            ));
        }
    }
    for i in st["inputs"].as_array().into_iter().flatten() {
        if i["delay"]["cut_short"].is_string() {
            let (text, f) = delay_short(i);
            out.push(problem("delay_short", "warning", &text, f));
        }
        if let Some(e) = i["read_back_error"].as_str() {
            out.push(problem(
                "gpu_read_failed",
                "warning",
                &format!(
                    "{}: its pictures can't be read back from the GPU, the last one stays: {e}",
                    label(i)
                ),
                json!({"input": i["id"], "label": label(i), "error": e}),
            ));
        }
        if let Some(e) = camera_error(i) {
            out.push(problem(
                "camera_unreachable",
                "warning",
                &format!("{}'s camera doesn't answer: {e}", label(i)),
                json!({"input": i["id"], "label": label(i), "error": e}),
            ));
        }
    }
    // A file that can't be read: its last picture stays, and a looped one is opened again
    // until it can be. (It was in the log alone.) A list's item: skipped, whatever the list
    // does since (playing its others, ended, stopped with none left to play).
    for (id, m) in st["media"].as_object().into_iter().flatten() {
        let skipped = &m["list"]["skipped"];
        let failed = match skipped.is_object() {
            true => skipped,
            false if m["state"] == "failed" => m,
            false => continue,
        };
        let error = s(failed, "error");
        if error.is_empty() {
            continue;
        }
        let id: Value = id.parse::<u64>().map_or_else(|_| json!(id), |n| json!(n));
        let name = st["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| i["id"] == id)
            .map(label)
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| s(failed, "path").to_owned());
        out.push(problem(
            "file_failed",
            "warning",
            &format!("{name}: {error}"),
            json!({"input": id, "path": failed["path"], "error": error}),
        ));
    }
    if let Some(e) = st["compositor"]
        .as_str()
        .and_then(|c| c.strip_prefix("CPU (the GPU failed"))
    {
        let error = e.trim_start_matches(" earlier").trim_start_matches(": ");
        let error = error.strip_suffix(')').unwrap_or(error);
        out.push(problem(
            "gpu_failed",
            "warning",
            &format!(
                "the GPU failed: the switcher composes on the CPU until the GPU works again ({error})"
            ),
            json!({"error": error}),
        ));
    }
    // A sound card lost while it runs (each is opened again by its own thread).
    for (part, status, card) in [
        (
            "program",
            &st["audio"]["card"],
            &st["audio"]["source"]["card"],
        ),
        (
            "monitor",
            &st["monitor"]["card_status"],
            &st["monitor"]["card"],
        ),
    ] {
        if let Some(e) = status["error"].as_str().filter(|e| e.starts_with("lost")) {
            out.push(card_lost(part, card, e));
        }
    }
    for f in st["feeds"].as_array().into_iter().flatten() {
        if f["linked"] == false {
            out.push(problem(
                "desk_link_lost",
                "warning",
                &format!("the desk {} doesn't answer", s(f, "desk")),
                json!({"output": f["output"], "desk": f["desk"]}),
            ));
        }
    }
    out
}

/// The `program`'s or the `monitor`'s sound `card` away (`""` or null: the default one).
fn card_lost(part: &str, card: &Value, error: &str) -> Value {
    let name = card.as_str().filter(|c| !c.is_empty());
    problem(
        "sound_card_lost",
        "warning",
        &format!(
            "the {part}'s sound card {}: {error}",
            name.unwrap_or("(the default one)")
        ),
        json!({"part": part, "card": card, "error": error}),
    )
}

impl Service {
    /// What is wrong now (§S.37): in the state `s` (the inputs, cameras, feeds, streams),
    /// the saved settings and inputs not given back, the files not saved, the sources gone,
    /// the load.
    pub(super) fn problems_of(&self, s: &Value) -> Vec<Value> {
        let mut out = problems(s);
        out.extend(self.unapplied_problems(s));
        out.extend(self.unrestored_problems());
        out.extend(self.waiting_parts());
        if let Some(w) = &*self.monitor_card.lock_ok() {
            out.push(card_lost("monitor", &json!(w.card), &w.error));
        }
        if let Some(setup) = &*self.half_loaded.lock_ok() {
            out.push(problem(
                "setup_half_loaded",
                "warning",
                &format!(
                    "the switcher ended while it loaded the setup {setup}: what is here is part of that one and part of the one before; load one again"
                ),
                json!({"setup": setup}),
            ));
        }
        out.extend(self.store.problems());
        out.extend(self.failed_threads());
        out.extend(self.watcher.lock_ok().problems());
        out.extend(stream_problems(s));
        #[cfg(feature = "ffmpeg")]
        out.extend(self.streams.iso_reduced_problem());
        out.extend(watched_problems(s, &self.streams.watch.lock_ok()));
        out
    }

    /// The inputs' saved settings that couldn't be given back, as problems (§S.37) of the
    /// state `s`.
    fn unapplied_problems(&self, s: &Value) -> Vec<Value> {
        self.unapplied
            .lock_ok()
            .iter()
            .filter_map(|((field, id), u)| {
                let label = s["inputs"]
                    .as_array()?
                    .iter()
                    .find(|i| i["id"].as_u64() == Some(u64::from(*id)))?["label"]
                    .as_str()?;
                Some(problem(
                    "setting_not_restored",
                    "warning",
                    &format!(
                        "{label}: its saved {} can't be given back: {}",
                        setting_name(field),
                        u.error
                    ),
                    json!({"input": id, "label": label, "setting": field, "error": u.error}),
                ))
            })
            .collect()
    }

    /// The saved inputs still to be made, as problems (§S.37). (Not one that only waits for
    /// its sender: nothing is wrong with it.)
    pub(super) fn unrestored_problems(&self) -> Vec<Value> {
        let waiting = self.unrestored.lock_ok().clone();
        waiting
            .iter()
            .filter(|u| u.error != super::WAITS_FOR_SENDER)
            .filter_map(|u| {
                let label = hide_in_text(&self.sw.label_of(u.id)?, &u.saved);
                Some(problem(
                    "input_not_restored",
                    "warning",
                    &format!("the saved input {label} isn't here yet: {}", u.error),
                    json!({"input": u.id, "label": label, "uid": self.sw.uid_of(u.id),
                        "error": u.error}),
                ))
            })
            .collect()
    }
}

/// The streams and recordings of a state refused by their platform or stopped for good.
fn stream_problems(st: &Value) -> Vec<Value> {
    let streams = st["streams"].as_array().into_iter().flatten();
    streams.filter_map(refused_or_stopped).collect()
}

/// The problem of the stream or recording `d` when its platform refused it or it stopped for
/// good.
fn refused_or_stopped(d: &Value) -> Option<Value> {
    let name = s(d, "name");
    match (d["reason"].as_str(), d["state"].as_str()) {
        (Some("auth_expired"), _) => Some(problem(
            "stream_auth_expired",
            "error",
            &format!("{name}: the platform refused the stream's key or login"),
            of_stream(d, json!({"error": d["error"]})),
        )),
        (_, Some("failed")) => Some(problem(
            "stream_failed",
            "error",
            &format!("{name}: {}", d["error"].as_str().unwrap_or("failed")),
            of_stream(d, json!({"error": d["error"]})),
        )),
        _ => None,
    }
}

/// A problem's fields `f` with the stream or recording `d` of the state it is about:
/// `destination`, its id there, `saved`, the saved destination it was started from, and
/// `iso`, the input it records on its own.
fn of_stream(d: &Value, mut f: Value) -> Value {
    f["destination"] = d["id"].clone();
    if d["saved"].is_string() {
        f["saved"] = d["saved"].clone();
    }
    if d["iso"].is_number() {
        f["iso"] = d["iso"].clone();
    }
    f
}

/// What the health watch found of a state's streams and recordings (`watch`, by id) that
/// lasts: a trouble, unless [`refused_or_stopped`] says it already, and a disk almost full.
fn watched_problems(st: &Value, watch: &BTreeMap<u64, Watched>) -> Vec<Value> {
    let mut out = Vec::new();
    for d in st["streams"].as_array().into_iter().flatten() {
        let Some(w) = d["id"].as_u64().and_then(|id| watch.get(&id)) else {
            continue;
        };
        let name = s(d, "name");
        if !w.alerted.is_empty() && refused_or_stopped(d).is_none() {
            out.push(problem(
                "stream_trouble",
                w.alerted,
                &format!("{name}: {}", w.why),
                of_stream(d, json!({"health": w.alerted, "why": w.why})),
            ));
        }
        if w.disk_is_low() {
            // (The desk's fields, but for its recording's folder: this one is a file.)
            out.push(problem(
                "disk_low",
                w.disk,
                &disk_text(name, w.free),
                of_stream(
                    d,
                    json!({"path": d["target"],
                       "free_gb": (w.free as f64 / 1e8).round() / 10.0,
                       "free_bytes": w.free}),
                ),
            ));
        }
    }
    out
}

/// What is said of the recording `name` with `free` bytes left on its disk.
fn disk_text(name: &str, free: u64) -> String {
    let gb = free as f64 / 1e9;
    format!("{name}: the disk is almost full ({gb:.1} GB left)")
}

/// One of the switcher's own files (`file`) that couldn't be saved, and why.
pub(super) fn state_not_saved(file: &str, error: &str) -> Value {
    problem(
        "state_not_saved",
        "error",
        &format!("{file} couldn't be saved: {error}"),
        json!({"file": file, "error": error}),
    )
}

/// One of them that couldn't be read, so isn't written over, and why (which says when it
/// comes back, for one read only at the start). The same problem as [`state_not_saved`].
pub(super) fn state_not_read(file: &str, error: &str) -> Value {
    let mut p = state_not_saved(file, error);
    p["text"] = json!(format!(
        "{file} couldn't be read, so it isn't written: {error}"
    ));
    p
}

/// How long a stream's or recording's trouble lasts before it is an alert (a reconnect of a
/// second or two isn't).
const ALERT_AFTER: Duration = Duration::from_secs(4);

/// An alert (§S.30): its level and text.
pub(super) type Alert = (&'static str, String);

/// What the health watch knows of one destination (§S.30).
#[derive(Debug, Clone)]
pub(super) struct Watched {
    /// `"ok"`, `"warning"` or `"error"`, and since when.
    level: &'static str,
    since: Option<Instant>,
    /// The level last alerted (`""`: none, or back to normal).
    alerted: &'static str,
    /// Why, as last seen at the level alerted.
    why: String,
    /// A recording's disk: `"warning"` or `"error"` alerted, else `""`.
    disk: &'static str,
    /// The bytes free on it at the last look.
    free: u64,
}

// (Without FFmpeg there are no streams to watch.)
#[cfg_attr(not(feature = "ffmpeg"), allow(dead_code))]
impl Watched {
    /// One just started: well.
    pub(super) fn new() -> Watched {
        Watched {
            level: "ok",
            since: None,
            alerted: "",
            why: String::new(),
            disk: "",
            free: 0,
        }
    }

    /// The health of the destination `name` at this look (`level`, and `why`): the alert due,
    /// once a trouble has lasted [`ALERT_AFTER`] (`lowered`, its rate brought down: at once,
    /// being the rate control's own verdict) and once it is over.
    pub(super) fn health(
        &mut self,
        name: &str,
        level: &'static str,
        why: &str,
        lowered: bool,
        now: Instant,
    ) -> Option<Alert> {
        if self.level != level {
            self.level = level;
            self.since = Some(now);
        }
        let lasted = self.since.map_or(Duration::ZERO, |t| now - t);
        let due = lasted >= ALERT_AFTER || lowered;
        let alert = if level != "ok" && self.alerted != level && due {
            self.alerted = level;
            Some((level, format!("{name}: {why}")))
        } else if level == "ok" && !self.alerted.is_empty() {
            self.alerted = "";
            Some(("ok", format!("{name}: back to normal")))
        } else {
            None
        };
        if self.alerted == level && self.why != why {
            self.why = why.to_owned();
        }
        alert
    }

    /// The disk of the recording `name` at this look (bytes free, and in all): the alert due
    /// as it fills.
    pub(super) fn disk(&mut self, name: &str, free: u64, total: u64) -> Option<Alert> {
        self.free = free;
        let disk = idn_web::problems::disk_level(free, total, self.disk);
        if disk == self.disk {
            return None;
        }
        self.disk = disk;
        (!disk.is_empty()).then(|| (disk, disk_text(name, free)))
    }

    /// The recording stopped for good: its disk is no longer looked at.
    pub(super) fn disk_let_go(&mut self) {
        self.disk = "";
    }

    /// Whether the recording's disk is almost full.
    pub(super) fn disk_is_low(&self) -> bool {
        !self.disk.is_empty()
    }
}

/// What the watch keeps between rounds.
#[derive(Default)]
pub struct Watcher {
    pub before: Value,
    /// Network inputs whose source isn't listed: the source, since when, and whether said.
    unlisted: BTreeMap<u64, (String, Instant, bool)>,
    /// Each listed source's address as last seen, by name.
    addr_of: BTreeMap<String, String>,
    /// The engine's late frames at the last round, and the overload: since when, why,
    /// and when it last showed.
    late: Option<u64>,
    pub overloaded: Option<(Instant, &'static str)>,
    calm_since: Option<Instant>,
    /// Inputs gone or renamed now, for the problems: id → the problem.
    pub sources: BTreeMap<u64, Value>,
    /// The stream inputs, by id.
    streams_in: BTreeMap<u64, StreamInSeen>,
}

/// A stream input as the watch knows it.
#[derive(Default)]
struct StreamInSeen {
    /// It was received since it is here.
    received: bool,
    /// Not received since, and as its program says it.
    down: Option<(Instant, String)>,
    label: String,
    /// Down for [`STREAM_IN_DOWN`].
    lost: bool,
}

impl Watcher {
    /// Network inputs' sources gone from the network (not listed for [`GONE_AFTER`]) or
    /// renamed (another name at the same address); `listed`: every source with its
    /// address, `None` while the list isn't read yet. With nothing listed at all, an input
    /// still connected isn't gone: it is the list that is missing (the Discovery Server
    /// away).
    pub fn sources(
        &mut self,
        st: &Value,
        listed: Option<&[(String, String)]>,
        now: Instant,
    ) -> Vec<Ev> {
        let mut out = Vec::new();
        let Some(listed) = listed else {
            return out;
        };
        let names: BTreeSet<&str> = listed.iter().map(|(n, _)| n.as_str()).collect();
        let inputs = network_inputs(st);
        self.unlisted.retain(|id, _| inputs.contains_key(id));
        self.sources.retain(|id, _| inputs.contains_key(id));
        for (id, i) in &inputs {
            let src = i["source"]["network"].as_str().unwrap_or("");
            // Pointed at another source since: what was watched for the old one goes (its
            // problem, its time, whether it was said).
            if self.unlisted.get(id).is_some_and(|(was, _, _)| was != src) {
                self.unlisted.remove(id);
                self.sources.remove(id);
            }
            // An address, or a routing source's way of naming: only names are watched.
            if src.is_empty() || (src.contains(':') && !src.contains('(')) {
                self.sources.remove(id);
                continue;
            }
            if names.contains(src) {
                if self.unlisted.remove(id).is_some_and(|(_, _, said)| said) {
                    out.push((
                        "gone",
                        "ok",
                        format!("{src} is on the network again"),
                        json!({"input": id, "source": src, "over": true}),
                    ));
                }
                self.sources.remove(id);
                continue;
            }
            if listed.is_empty() && i["connected"] == true {
                self.unlisted.retain(|k, (_, _, said)| k != id || *said);
                continue;
            }
            let e = self
                .unlisted
                .entry(*id)
                .or_insert_with(|| (src.to_owned(), now, false));
            if e.2 || now.duration_since(e.1) < GONE_AFTER {
                continue;
            }
            e.2 = true;
            // Renamed: its last address is listed under another name.
            let renamed = self
                .addr_of
                .get(src)
                .filter(|a| !a.is_empty())
                .and_then(|a| listed.iter().find(|(n, x)| x == a && n != src))
                .map(|(n, _)| n.clone());
            let (ev, text, f) = match &renamed {
                Some(to) => (
                    "renamed",
                    format!("{src} is now named {to}: the input still asks for the old name"),
                    json!({"input": id, "source": src, "to": to}),
                ),
                None => (
                    "gone",
                    format!("{src} isn't on the network any more"),
                    json!({"input": id, "source": src}),
                ),
            };
            self.sources
                .insert(*id, problem(ev, "warning", &text, f.clone()));
            out.push((ev, "warning", text, f));
        }
        for (n, a) in listed {
            self.addr_of.insert(n.clone(), a.clone());
        }
        // Bounded: names not listed now let go past 4096.
        if self.addr_of.len() > 4096 {
            self.addr_of.retain(|n, _| names.contains(n.as_str()));
        }
        out
    }

    /// The stream inputs of `media` (the state's, by input): one that isn't received for
    /// [`STREAM_IN_DOWN`] is lost, an event if it was received before (one that listens for
    /// its first caller isn't), and again once it is. (The link to its program stays up all
    /// the while: nothing else said so, and the last picture stayed.)
    pub fn stream_inputs(&mut self, st: &Value, media: &Value, now: Instant) -> Vec<Ev> {
        let mut out = Vec::new();
        let label_of = |id: u64| {
            let mut all = st["inputs"].as_array().into_iter().flatten();
            all.find(|i| i["id"].as_u64() == Some(id)).map(label)
        };
        let of = |id: &u64| &media[id.to_string()]["stream"];
        self.streams_in.retain(|id, _| of(id).is_object());
        for (id, m) in media.as_object().into_iter().flatten() {
            let (Ok(id), Some(state)) = (id.parse::<u64>(), m["stream"]["state"].as_str()) else {
                continue;
            };
            let seen = self.streams_in.entry(id).or_default();
            if let Some(l) = label_of(id) {
                seen.label = l;
            }
            let name = &seen.label;
            if state == "receiving" {
                seen.down = None;
                if std::mem::take(&mut seen.lost) && seen.received {
                    let f = json!({"input": id, "label": name, "over": true});
                    let text = format!("{name}: its stream is received again");
                    out.push(("stream_input_lost", "ok", text, f));
                }
                seen.received = true;
                continue;
            }
            let down = seen.down.get_or_insert_with(|| (now, String::new()));
            state.clone_into(&mut down.1);
            if !seen.lost && now.duration_since(down.0) >= STREAM_IN_DOWN {
                seen.lost = true;
                if seen.received {
                    let f = json!({"input": id, "label": name, "state": state});
                    let text = format!("{name}: its stream isn't received ({state})");
                    out.push(("stream_input_lost", "warning", text, f));
                }
            }
        }
        out
    }

    /// The engine's load (each round, about a second): `late_frames` growing by
    /// [`LATE_PER_ROUND`] or more, or `skipping` (an encoder skipping pictures) starts an
    /// overload; [`CALM_AFTER`] without either ends it.
    pub fn load(&mut self, st: &Value, skipping: bool, now: Instant) -> Vec<Ev> {
        let late = st["late_frames"].as_u64().unwrap_or(0);
        let grew = self
            .late
            .is_some_and(|l| late.saturating_sub(l) >= LATE_PER_ROUND);
        self.late = Some(late);
        let why = if grew {
            Some("compositor")
        } else if skipping {
            Some("encoder")
        } else {
            None
        };
        let mut out = Vec::new();
        match (why, self.overloaded) {
            (Some(part), None) => {
                self.overloaded = Some((now, part));
                self.calm_since = None;
                out.push((
                    "overloaded",
                    "warning",
                    match part {
                        "compositor" => format!(
                            "the switcher can't keep up: frames late (each takes {:.1} ms)",
                            st["frame_ms"].as_f64().unwrap_or(0.0)
                        ),
                        _ => "the encoder can't keep up: pictures skipped".to_owned(),
                    },
                    json!({"part": part, "frame_ms": st["frame_ms"], "late_frames": late}),
                ));
            }
            (Some(_), Some(_)) => self.calm_since = None,
            (None, Some((_, part))) => {
                let calm = *self.calm_since.get_or_insert(now);
                if now.duration_since(calm) >= CALM_AFTER {
                    self.overloaded = None;
                    self.calm_since = None;
                    out.push((
                        "overloaded",
                        "ok",
                        "the switcher keeps up again".to_owned(),
                        json!({"part": part, "over": true}),
                    ));
                }
            }
            (None, None) => {}
        }
        out
    }

    /// What is wrong now of what it watches: the sources gone or renamed, the overload.
    fn problems(&self) -> Vec<Value> {
        let mut out: Vec<Value> = self.sources.values().cloned().collect();
        for (id, seen) in self.streams_in.iter().filter(|(_, s)| s.lost) {
            let state = seen.down.as_ref().map_or("", |d| d.1.as_str());
            let name = &seen.label;
            let (level, text) = match seen.received {
                true => (
                    "warning",
                    format!("{name}: its stream isn't received ({state})"),
                ),
                false => (
                    "info",
                    format!("{name}: its stream wasn't received yet ({state})"),
                ),
            };
            out.push(problem(
                "stream_input_lost",
                level,
                &text,
                json!({"input": id, "label": name, "state": state}),
            ));
        }
        if let Some((since, part)) = self.overloaded {
            out.push(problem(
                "overloaded",
                "warning",
                &format!("the {part} can't keep up"),
                json!({"part": part, "for_s": since.elapsed().as_secs()}),
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names of the problems, and the first one's text.
    fn told(p: &[Value]) -> (Vec<&str>, &str) {
        (
            p.iter().map(|x| s(x, "problem")).collect(),
            p.first().map_or("", |x| s(x, "text")),
        )
    }

    /// An input's own recording that failed says which input.
    #[test]
    fn a_failed_iso_says_its_input() {
        let st = json!({"streams": [
            {"id": 4, "name": "cam.mp4", "state": "failed", "error": "disk full", "iso": 2},
            {"id": 5, "name": "all.mp4", "state": "failed", "error": "disk full", "iso": null}]});
        let p = stream_problems(&st);
        assert_eq!(p[0]["problem"], "stream_failed");
        assert_eq!(p[0]["iso"], 2);
        assert!(p[1].get("iso").is_none());
    }

    /// A stream refused, one stopped for good; one that runs or tries again is no problem.
    #[test]
    fn streams_refused_or_stopped_are_problems() {
        let st = json!({"streams": [
            {"id": 1, "name": "Web", "state": "live", "error": "", "reason": null},
            {"id": 2, "name": "Away", "state": "retrying", "error": "timed out", "reason": null},
            {"id": 3, "name": "Key", "state": "retrying", "error": "HTTP 403",
             "reason": "auth_expired", "saved": "d1"},
            {"id": 4, "name": "File", "state": "failed", "error": "disk full", "reason": null},
        ]});
        assert_eq!(
            stream_problems(&st),
            [
                json!({"problem": "stream_auth_expired", "level": "error",
                    "text": "Key: the platform refused the stream's key or login",
                    "destination": 3, "error": "HTTP 403", "saved": "d1"}),
                json!({"problem": "stream_failed", "level": "error", "text": "File: disk full",
                    "destination": 4, "error": "disk full"}),
            ]
        );
        assert!(stream_problems(&json!({})).is_empty());
    }

    /// The overload and a source gone, for as long as they last.
    #[test]
    fn what_the_watch_found_is_a_problem_while_it_lasts() {
        let t0 = Instant::now();
        let mut w = Watcher::default();
        assert!(w.problems().is_empty());
        let load = json!({"late_frames": 0, "frame_ms": 2.0});
        w.load(&load, true, t0);
        let p = w.problems();
        assert_eq!(told(&p), (vec!["overloaded"], "the encoder can't keep up"));
        assert_eq!(
            (&p[0]["level"], &p[0]["part"]),
            (&json!("warning"), &json!("encoder"))
        );
        assert!(p[0]["for_s"].is_u64());
        w.load(&load, false, t0 + Duration::from_secs(1));
        w.load(&load, false, t0 + Duration::from_secs(12));
        assert!(w.problems().is_empty());
        let st = state(None, 0, true, 1920, 60.0);
        let other = [("X (Y)".to_owned(), "10.0.0.9:5961".to_owned())];
        w.sources(&st, Some(&other), t0);
        w.sources(&st, Some(&other), t0 + Duration::from_secs(11));
        assert_eq!(
            told(&w.problems()),
            (vec!["gone"], "BOOTH (Cam 1) isn't on the network any more")
        );
    }

    /// A stream input that stops coming is one event and a problem, and one event more when
    /// it is back; one never received yet is a problem to know of only.
    #[test]
    fn a_stream_input_that_stops_is_said() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let st = json!({"inputs": [{"id": 4, "label": "Roof"}, {"id": 5, "label": "Guest"}]});
        let media = |roof: &str| {
            json!({"4": {"stream": {"state": roof}}, "5": {"stream": {"state": "connecting"}},
                "6": {"path": "a.mp4", "state": "playing"}})
        };
        let mut w = Watcher::default();
        assert!(w.stream_inputs(&st, &media("receiving"), at(0)).is_empty());
        assert!(w.stream_inputs(&st, &media("waiting"), at(1)).is_empty());
        assert!(w.stream_inputs(&st, &media("receiving"), at(3)).is_empty());
        assert!(w.problems().is_empty());
        assert!(w.stream_inputs(&st, &media("waiting"), at(4)).is_empty());
        let e = w.stream_inputs(&st, &media("no answer"), at(9));
        assert_eq!(names(&e), ["stream_input_lost"]);
        assert_eq!(
            e[0].3,
            json!({"input": 4, "label": "Roof", "state": "no answer"})
        );
        assert!(w.stream_inputs(&st, &media("no answer"), at(20)).is_empty());
        let levels: Vec<Value> = w.problems().iter().map(|p| p["level"].clone()).collect();
        assert_eq!(levels, ["warning", "info"]);
        let e = w.stream_inputs(&st, &media("receiving"), at(21));
        assert_eq!((names(&e), e[0].1), (vec!["stream_input_lost"], "ok"));
        assert_eq!(w.problems().len(), 1);
        w.stream_inputs(&json!({}), &json!({}), at(22));
        assert!(w.problems().is_empty());
    }

    /// The GPU's failure and a sound card away are problems, by what the state says of them.
    #[test]
    fn a_failed_gpu_and_a_lost_card_are_problems() {
        let p = problems(&json!({
            "compositor": "CPU (the GPU failed: device lost)",
            "audio": {"source": {"card": "Desk", "first": 1},
                "card": {"error": "lost: opening it again"}},
            "monitor": {"card": "", "card_status": {"device": "x"}},
        }));
        let all: Vec<&Value> = p.iter().map(|p| &p["problem"]).collect();
        assert_eq!(all, ["gpu_failed", "sound_card_lost"]);
        assert_eq!(p[0]["error"], "device lost");
        assert_eq!(
            (&p[1]["part"], &p[1]["card"]),
            (&json!("program"), &json!("Desk"))
        );
        assert!(problems(&json!({"compositor": "CPU (no GPU here)"})).is_empty());
    }

    /// A file not saved, with its name and why.
    #[test]
    fn a_file_not_saved_says_which() {
        assert_eq!(
            state_not_saved("clock.json", "no space"),
            json!({"problem": "state_not_saved", "level": "error",
                "text": "clock.json couldn't be saved: no space",
                "file": "clock.json", "error": "no space"})
        );
        let unread = state_not_read("clock.json", "denied");
        assert_eq!(unread["problem"], "state_not_saved");
        assert_eq!(
            unread["text"],
            "clock.json couldn't be read, so it isn't written: denied"
        );
    }

    /// A stream's trouble is an alert after four seconds, once, and once more when over; a
    /// shorter one is none; a lowered rate is one at once.
    #[test]
    fn a_lasting_trouble_is_an_alert() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut w = Watched::new();
        assert_eq!(w.health("Web", "ok", "", false, at(0)), None);
        assert_eq!(w.health("Web", "error", "reconnecting", false, at(2)), None);
        assert_eq!(w.health("Web", "ok", "", false, at(4)), None);
        assert_eq!(w.health("Web", "error", "reconnecting", false, at(6)), None);
        assert_eq!(w.health("Web", "error", "reconnecting", false, at(8)), None);
        assert_eq!(
            w.health("Web", "error", "reconnecting", false, at(10)),
            Some(("error", "Web: reconnecting".to_owned()))
        );
        assert_eq!(
            w.health("Web", "error", "reconnecting", false, at(12)),
            None
        );
        assert_eq!(
            w.health("Web", "ok", "", false, at(14)),
            Some(("ok", "Web: back to normal".to_owned()))
        );
        assert_eq!(w.health("Web", "ok", "", false, at(16)), None);
        assert_eq!(
            w.health("Web", "warning", "slowed", true, at(18)),
            Some(("warning", "Web: slowed".to_owned()))
        );
    }

    /// A stream's trouble is a problem from its alert until it is well again, saying why as
    /// it is now; one refused or stopped for good is told as that only.
    #[test]
    fn a_streams_trouble_is_a_problem_while_it_lasts() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let st = json!({"streams": [{"id": 7, "name": "Web", "state": "retrying"}]});
        let mut watch = BTreeMap::from([(7, Watched::new())]);
        let mut look = |st: &Value, level: &'static str, why: &str, lowered: bool, now| {
            let w = watch.get_mut(&7).unwrap();
            w.health("Web", level, why, lowered, now);
            watched_problems(st, &watch)
        };
        let trouble = |level: &str, why: &str| {
            json!({"problem": "stream_trouble", "level": level, "text": format!("Web: {why}"),
                "destination": 7, "health": level, "why": why})
        };
        assert!(look(&st, "error", "reconnecting", false, at(0)).is_empty());
        assert!(look(&st, "error", "reconnecting", false, at(2)).is_empty());
        assert_eq!(
            look(&st, "error", "reconnecting", false, at(4)),
            [trouble("error", "reconnecting")]
        );
        assert_eq!(
            look(&st, "error", "reconnecting (timed out)", false, at(6)),
            [trouble("error", "reconnecting (timed out)")]
        );
        // Up again but behind: the error until that has lasted too.
        assert_eq!(
            look(&st, "warning", "2.0 s behind", false, at(8)),
            [trouble("error", "reconnecting (timed out)")]
        );
        assert_eq!(
            look(&st, "warning", "2.5 s behind", false, at(12)),
            [trouble("warning", "2.5 s behind")]
        );
        assert!(look(&st, "ok", "", false, at(14)).is_empty());
        // A lowered rate at once.
        assert_eq!(
            look(&st, "warning", "slowed", true, at(16)),
            [trouble("warning", "slowed")]
        );
        // Told by its own problem.
        for told in [
            json!({"id": 7, "name": "Web", "state": "failed"}),
            json!({"id": 7, "name": "Web", "state": "retrying", "reason": "auth_expired"}),
        ] {
            let st = json!({"streams": [told]});
            assert_eq!(stream_problems(&st).len(), 1);
            assert!(look(&st, "warning", "slowed", true, at(18)).is_empty());
        }
        // Taken away: nothing of it.
        assert!(look(&json!({"streams": []}), "warning", "slowed", true, at(20)).is_empty());
    }

    /// A recording's disk almost full is a problem at the alert's level, with what is free
    /// now, until there is room or the recording stops for good.
    #[test]
    fn a_low_disk_is_a_problem_while_it_lasts() {
        const GB: u64 = 1_000_000_000;
        let st = json!({"streams": [
            {"id": 3, "name": "Rec", "state": "live", "target": "/rec/a.mp4"}]});
        let mut watch = BTreeMap::from([(3, Watched::new())]);
        let mut look = |free: u64| {
            watch.get_mut(&3).unwrap().disk("Rec", free, 100 * GB);
            watched_problems(&st, &watch)
        };
        let low = |level: &str, gb: f64, bytes: u64| {
            json!({"problem": "disk_low", "level": level,
                "text": format!("Rec: the disk is almost full ({gb:.1} GB left)"),
                "destination": 3, "path": "/rec/a.mp4", "free_gb": gb, "free_bytes": bytes})
        };
        assert!(look(50 * GB).is_empty());
        assert_eq!(look(4 * GB), [low("warning", 4.0, 4 * GB)]);
        assert_eq!(look(3 * GB), [low("warning", 3.0, 3 * GB)]);
        assert_eq!(look(GB / 2), [low("error", 0.5, GB / 2)]);
        assert!(look(50 * GB).is_empty());
        assert_eq!(look(4 * GB).len(), 1);
        watch.get_mut(&3).unwrap().disk_let_go();
        assert!(watched_problems(&st, &watch).is_empty());
    }

    /// A recording's disk filling: an alert at each level it comes to, none with room again.
    #[test]
    fn a_filling_disk_is_an_alert() {
        const GB: u64 = 1_000_000_000;
        let mut w = Watched::new();
        assert_eq!(w.disk("Rec", 50 * GB, 100 * GB), None);
        assert_eq!(
            w.disk("Rec", 4 * GB, 100 * GB),
            Some((
                "warning",
                "Rec: the disk is almost full (4.0 GB left)".to_owned()
            ))
        );
        assert_eq!(w.disk("Rec", 3 * GB, 100 * GB), None);
        assert_eq!(
            w.disk("Rec", GB / 2, 100 * GB),
            Some((
                "error",
                "Rec: the disk is almost full (0.5 GB left)".to_owned()
            ))
        );
        assert_eq!(w.disk("Rec", 50 * GB, 100 * GB), None);
        assert_eq!(w.disk, "");
    }

    fn state(lost: Option<&str>, attempts: u64, connected: bool, w: u64, fps: f64) -> Value {
        json!({
            "format": {"width": 1920, "height": 1080, "fps": [60, 1]},
            "inputs": [{"id": 3, "label": "Cam 1", "source": {"network": "BOOTH (Cam 1)"},
                        "lost": lost, "attempts": attempts, "connected": connected,
                        "width": w, "height": if w == 0 { 0 } else { 1080 }, "fps": fps}],
            "feeds": [],
        })
    }

    fn names(e: &[Ev]) -> Vec<&str> {
        e.iter().map(|x| x.0).collect()
    }

    /// A source lost: `lost` with its reason and cause, `reconnecting` at each attempt,
    /// `recovered` when it is back; another site's source says so.
    #[test]
    fn a_lost_source_reconnects_and_recovers() {
        let up = state(None, 0, true, 1920, 60.0);
        let lost = state(Some("connection timed out"), 0, false, 1920, 60.0);
        let e = transitions(&up, &lost);
        assert_eq!(names(&e), ["lost"]);
        assert_eq!(e[0].3["cause"], "unreachable");
        assert_eq!(e[0].3["input"], 3);
        let a1 = state(Some("connection timed out"), 1, false, 1920, 60.0);
        let a2 = state(Some("connection timed out"), 2, false, 1920, 60.0);
        assert_eq!(transitions(&lost, &a1)[0].3["attempt"], 1);
        assert_eq!(names(&transitions(&a1, &a2)), ["reconnecting"]);
        assert!(transitions(&a2, &a2).is_empty());
        let back = transitions(&a2, &up);
        assert_eq!(names(&back), ["recovered"]);
        let other = state(
            Some("BOOTH (Cam 1) is enrolled with another site authority"),
            0,
            false,
            0,
            0.0,
        );
        assert_eq!(names(&transitions(&up, &other)), ["lost", "other_site"]);
        assert_eq!(problems(&a2)[0]["problem"], "lost");
        assert!(problems(&up).is_empty());
    }

    /// A 30 frames a second camera on a 60 program, and a 720p one: format mismatches,
    /// once each.
    #[test]
    fn format_mismatch_once() {
        let ok = state(None, 0, true, 1920, 59.94);
        let slow = state(None, 0, true, 1920, 30.0);
        let e = transitions(&ok, &slow);
        assert_eq!(names(&e), ["format_mismatch"]);
        assert_eq!(e[0].1, "warning");
        assert!(transitions(&slow, &slow).is_empty());
        let small = state(None, 0, true, 1280, 60.0);
        assert_eq!(transitions(&ok, &small)[0].1, "info");
        assert!(transitions(&ok, &ok).is_empty());
    }

    /// An input only the multiview shows comes at its tile's size: no mismatch of size,
    /// until it is asked for whole and is another size; its frame rate is its own.
    #[test]
    fn a_tiles_size_is_no_mismatch() {
        let small = |fps: f64| {
            let mut s = state(None, 0, true, 640, fps);
            s["inputs"][0]["height"] = json!(360);
            s["inputs"][0]["small"] = json!(true);
            s
        };
        let new = json!({"inputs": [], "feeds": []});
        assert!(transitions(&new, &small(60.0)).is_empty());
        assert!(problems(&small(60.0)).is_empty());
        assert!(transitions(&small(60.0), &state(None, 0, true, 1920, 60.0)).is_empty());
        let e = transitions(&small(60.0), &state(None, 0, true, 1280, 60.0));
        assert_eq!(names(&e), ["format_mismatch"]);
        assert_eq!(names(&transitions(&new, &small(30.0))), ["format_mismatch"]);
    }

    /// Cameras not answering and desks' feeds lost, both ways.
    #[test]
    fn cameras_and_desk_links() {
        let cam = |e: Option<&str>| {
            json!({"inputs": [{"id": 1, "label": "PTZ", "source": {"ptz": {}},
            "camera": {"error": e}}], "feeds": [{"output": "P (Program)", "desk": "FOH (Mixer)", "linked": e.is_none()}]})
        };
        let e = transitions(&cam(None), &cam(Some("timed out")));
        assert_eq!(names(&e), ["camera_unreachable", "desk_link_lost"]);
        let e = transitions(&cam(Some("timed out")), &cam(None));
        assert_eq!(names(&e), ["camera_unreachable", "desk_link"]);
        assert_eq!(e[0].1, "ok");
        assert_eq!(problems(&cam(Some("x"))).len(), 2);
        // A VISCA camera with no reply to a command.
        let silent = |answering: bool| {
            json!({"inputs": [{"id": 1, "label": "PTZ", "camera": {"error": null,
            "answering": answering, "reply": {"state": "none"}}}]})
        };
        let e = transitions(&silent(true), &silent(false));
        assert_eq!(names(&e), ["camera_unreachable"]);
        assert!(e[0].2.contains("no reply"));
        assert_eq!(
            names(&transitions(&silent(false), &silent(true))),
            ["camera_unreachable"]
        );
        assert!(problems(&silent(true)).is_empty());
    }

    /// An input whose pictures can't be read back from the GPU: a problem while it lasts.
    #[test]
    fn a_failed_read_from_the_gpu_is_a_problem() {
        let st = |error: Option<&str>| {
            json!({"inputs": [{"id": 4, "label": "Wide", "source": {"network": "A (Wide)"},
                "connected": true, "read_back_error": error}], "feeds": []})
        };
        assert!(problems(&st(None)).is_empty());
        let p = problems(&st(Some("device lost")));
        assert_eq!(p.len(), 1);
        assert_eq!(p[0]["problem"], "gpu_read_failed");
        assert_eq!(
            (&p[0]["input"], &p[0]["error"]),
            (&json!(4), &json!("device lost"))
        );
    }

    /// A file that can't be read is a problem while it lasts, by its input's label; one that
    /// plays, has ended or waits is none.
    #[test]
    fn a_file_that_cant_be_read_is_a_problem() {
        let st = |state: &str, error: &str| {
            json!({"inputs": [{"id": 6, "label": "Loop", "source": {"file": "/v/loop.mp4"}}],
                "media": {"6": {"path": "/v/loop.mp4", "state": state, "error": error}},
                "feeds": []})
        };
        for (state, error) in [
            ("playing", ""),
            ("ended", ""),
            ("waiting", ""),
            ("failed", ""),
        ] {
            assert!(problems(&st(state, error)).is_empty(), "{state}");
        }
        let p = problems(&st("failed", "No such file or directory; opening it again"));
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0]["problem"], "file_failed");
        assert_eq!(
            (&p[0]["input"], &p[0]["path"]),
            (&json!(6), &json!("/v/loop.mp4"))
        );
        let text = p[0].to_string();
        assert!(text.contains("Loop: No such file"), "{text}");
        // A list's item: whatever the list does since, with the item's own path.
        let list = |state: &str, skipped: Value| {
            json!({"inputs": [{"id": 6, "label": "Loop"}], "feeds": [],
                "media": {"6": {"path": "/v/good.mp4", "state": state, "error": "",
                    "list": {"skipped": skipped}}}})
        };
        for state in ["stopped", "playing", "ended"] {
            let gone = json!({"id": 2, "path": "/v/gone.mp4", "error": "No such file"});
            let p = problems(&list(state, gone));
            assert_eq!(p.len(), 1, "{state}: {p:?}");
            assert_eq!(p[0]["problem"], "file_failed");
            assert_eq!(p[0]["path"], "/v/gone.mp4");
            assert_eq!(p[0]["error"], "No such file");
            assert!(problems(&list(state, Value::Null)).is_empty(), "{state}");
        }
    }

    /// An input's picture delay cut short by the most held: a problem while it lasts, an
    /// event as it starts and as it ends (not again in between), with the hold asked for
    /// and reached.
    #[test]
    fn a_delay_cut_short_is_a_problem() {
        let st = |cut: Option<&str>, reached: u64| {
            json!({"inputs": [{"id": 4, "label": "Wide", "source": {"colour": "#000000"},
                "delay": {"picture_ms": 2000, "sound_ms": 0, "held": 75, "held_mb": 2040.0,
                          "held_mb_most": 2048.0, "hold_ms": 2000, "reached_ms": reached,
                          "cut_short": cut}}], "feeds": []})
        };
        let (full, short) = (st(None, 2000), st(Some("memory"), 1250));
        let e = transitions(&full, &short);
        assert_eq!(names(&e), ["delay_short"]);
        assert_eq!((e[0].1, e[0].3["by"].as_str()), ("warning", Some("memory")));
        let f = &e[0].3;
        assert_eq!(
            (f["reached_ms"].as_u64(), f["hold_ms"].as_u64()),
            (Some(1250), Some(2000))
        );
        assert!(e[0].2.contains("1250 ms of 2000 ms"), "{}", e[0].2);
        assert!(transitions(&short, &st(Some("memory"), 1240)).is_empty());
        let p = problems(&short);
        assert_eq!(
            (p.len(), p[0]["problem"].as_str()),
            (1, Some("delay_short"))
        );
        assert!(problems(&full).is_empty());
        let e = transitions(&short, &full);
        assert_eq!((names(&e), e[0].1), (vec!["delay_short"], "ok"));
        assert_eq!(e[0].3["over"], true);
        // Removed while cut short: nothing said of it.
        assert!(transitions(&short, &json!({"inputs": [], "feeds": []})).is_empty());
    }

    /// A stream refused by its platform is `auth_expired`; other errors aren't.
    #[test]
    fn a_streams_refusal_is_typed() {
        assert_eq!(
            stream_reason("rtmp: NetStream.Publish.BadName: invalid stream key"),
            Some("auth_expired")
        );
        assert_eq!(
            stream_reason("HTTP error 403 Forbidden"),
            Some("auth_expired")
        );
        assert_eq!(
            stream_reason("srt: connection rejected: BADSECRET"),
            Some("auth_expired")
        );
        assert_eq!(stream_reason("Connection timed out"), None);
        assert_eq!(stream_reason("Broken pipe"), None);
        // A key that expired, not a timer.
        assert_eq!(stream_reason("OAuth token expired"), Some("auth_expired"));
        assert_eq!(stream_reason("the key has expired"), Some("auth_expired"));
        assert_eq!(stream_reason("srt: connection timer expired"), None);
        // The codes only as numbers of their own.
        assert_eq!(stream_reason("HTTP/1.1 401"), Some("auth_expired"));
        assert_eq!(
            stream_reason("Permission denied: /rec/Sunday_1403.mp4"),
            None
        );
        assert_eq!(
            stream_reason("rtmp://host:14031/live: Connection refused"),
            None
        );
    }

    /// Late frames growing make the switcher overloaded, an encoder skipping too; ten
    /// quiet seconds end it.
    #[test]
    fn overloaded_starts_and_ends() {
        let t0 = Instant::now();
        let st = |late: u64| json!({"late_frames": late, "frame_ms": 18.0});
        let mut w = Watcher::default();
        assert!(w.load(&st(0), false, t0).is_empty());
        assert!(
            w.load(&st(1), false, t0 + Duration::from_secs(1))
                .is_empty()
        );
        let e = w.load(&st(9), false, t0 + Duration::from_secs(2));
        assert_eq!(
            (e[0].0, e[0].3["part"].as_str()),
            ("overloaded", Some("compositor"))
        );
        assert!(
            w.load(&st(9), false, t0 + Duration::from_secs(3))
                .is_empty()
        );
        assert!(
            w.load(&st(9), false, t0 + Duration::from_secs(8))
                .is_empty()
        );
        let e = w.load(&st(9), false, t0 + Duration::from_secs(14));
        assert_eq!((e[0].1, e[0].3["over"].as_bool()), ("ok", Some(true)));
        let e = w.load(&st(9), true, t0 + Duration::from_secs(15));
        assert_eq!(e[0].3["part"], "encoder");
    }

    /// A source not listed for 10 s is gone; one listed under another name at its address
    /// was renamed; listed again, it is back.
    #[test]
    fn sources_gone_and_renamed() {
        let t0 = Instant::now();
        let st = state(None, 0, true, 1920, 60.0);
        let mut w = Watcher::default();
        let listed = vec![("BOOTH (Cam 1)".to_owned(), "10.0.0.5:5961".to_owned())];
        assert!(w.sources(&st, Some(&listed), t0).is_empty());
        let renamed = vec![("BOOTH (Camera A)".to_owned(), "10.0.0.5:5961".to_owned())];
        assert!(
            w.sources(&st, Some(&renamed), t0 + Duration::from_secs(1))
                .is_empty()
        );
        let e = w.sources(&st, Some(&renamed), t0 + Duration::from_secs(12));
        assert_eq!(names(&e), ["renamed"]);
        assert_eq!(e[0].3["to"], "BOOTH (Camera A)");
        assert!(
            w.sources(&st, Some(&renamed), t0 + Duration::from_secs(13))
                .is_empty()
        );
        assert_eq!(w.sources.len(), 1);
        let e = w.sources(&st, Some(&listed), t0 + Duration::from_secs(14));
        assert_eq!((e[0].0, e[0].1), ("gone", "ok"));
        // Gone with nothing else at its address.
        let mut w = Watcher::default();
        let other = vec![("X (Y)".to_owned(), "10.0.0.9:5961".to_owned())];
        w.sources(&st, Some(&other), t0);
        assert_eq!(
            names(&w.sources(&st, Some(&other), t0 + Duration::from_secs(11))),
            ["gone"]
        );
        // The only source there was: gone as well, from an empty list, once it is no longer
        // connected.
        let mut w = Watcher::default();
        assert!(w.sources(&st, Some(&listed), t0).is_empty());
        let after = |s: u64| t0 + Duration::from_secs(s);
        assert!(w.sources(&st, Some(&[]), after(2)).is_empty());
        assert!(w.sources(&st, Some(&[]), after(20)).is_empty(), "connected");
        let lost = state(Some("connection timed out"), 0, false, 0, 0.0);
        assert!(w.sources(&lost, Some(&[]), after(21)).is_empty());
        assert_eq!(names(&w.sources(&lost, Some(&[]), after(32))), ["gone"]);
        assert_eq!(w.sources.len(), 1);
        let e = w.sources(&st, Some(&listed), after(33));
        assert_eq!((e[0].0, e[0].1), ("gone", "ok"));
        // No list yet: nothing.
        assert!(Watcher::default().sources(&st, None, t0).is_empty());
    }
}
