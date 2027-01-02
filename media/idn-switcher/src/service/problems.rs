//! Failure states as typed events (§S.37, idn-node.md §N.41): each second the switcher's
//! state is compared with the last one, and what changed for the worse (or back) is an
//! event on the push channel (`{"type": "event", "event", …}`) and, rate-limited, a line in
//! the Site Manager's log through the Node; what is wrong now is the state's `problems`.
//!
//! - Inputs (network sources in use): `lost` (with `reason` and `cause`), `reconnecting`
//!   (each new `attempt`), `recovered`, `other_site` (the source belongs to another site),
//!   `gone` (not connected, and not listed on the network, for 10 s), `renamed` (listed
//!   again under another name at the same address), `format_mismatch` (its size or frame
//!   rate isn't the program's).
//! - Delays: `delay_short` (an input's picture delay cut short by the most held, §S.28:
//!   `by` `pictures` or `memory`, a delay input's delay `delay_memory`; the hold asked for and
//!   reached), the same with `over`. `delay_needs_memory` (a problem only): an input's delays as
//!   set need more memory than this machine has free; nothing is cut for it. `delay_fills_gpu`
//!   (a problem only): for [`FILLS_GPU`] and longer an input has kept more pictures on the GPU
//!   than it may: they come faster than they are read into memory, or can't be read (not said
//!   beside `delay_thinned`).
//!   `delay_thinned` (a problem only): an input's delayed pictures are shown less often, `one_in`
//!   so many, as all of them would take more of the GPU's memory than they may and there is no
//!   time to read them from there beside the program's frames, or they can't be read from there
//!   (`gpu_stuck`; then also where they are to be kept whole). Until the last of those pictures
//!   has been shown. `delay_costs_program` (a problem only): delayed pictures are kept whole
//!   (`delay_memory`), and the program's frames were late for that within [`COSTS_FOR`].
//! - An HDR program: `hdr_pictures_missing` (a problem only): pictures were left out while it was
//!   recorded or streamed, within [`COSTS_FOR`]: the file or stream hasn't them.
//! - Pictures: `gpu_read_failed` (a problem only): an input's pictures, kept on the GPU,
//!   can't be read back from there; the last one read stays.
//! - Stream inputs: `stream_input_lost` (one that was received stopped coming for
//!   [`STREAM_IN_DOWN`]), the same with `over`; a problem of level `info` for one never
//!   received yet.
//! - Clips: `clip_player_failed` (a file or a list's item ended the program that played it,
//!   once more or for good: `bad`), the same with `over` once it plays again. Not
//!   `file_failed` (a problem only) then: a file that can't be read.
//! - Pictures' files: `picture_failed` (a still, a slide, a title's picture or a mask ended
//!   the program reading it, once more or for good: `bad`), the same with `over`.
//! - Compositing: `gpu_failed` (a problem only): the GPU failed, the switcher composes on
//!   the CPU until the GPU, tried again after a while, composes again.
//! - Compositing: `mixing_changed` (an event only): the program is mixed another way (`from`
//!   and `to`, `coded` or `linear`; `why`), which changes how a transition looks: `on_air`
//!   only where the GPU failed.
//! - PTZ: `camera_unreachable`, and the same with `over` once it answers.
//! - Sound: `realtime_refused` (a problem only): the system refused the program's sound
//!   threads real-time priority, and gave it to none; it runs all the same.
//! - Sound: `desk_link_lost` (a desk whose feed is taken stopped answering), `desk_link`
//!   (back). `sound_card_lost` (a problem only): the program's or the monitor's sound card
//!   is away, and tried again.
//! - Sound: `source_clock_wrong` (a source says it is on this
//!   machine's clock, but that cannot be: it is played by when its sound arrives), the same
//!   with `over` once it is believed again) and, in place of those, `clock_here_wrong` (all
//!   sources heard are off by the same: it is this machine's clock, the same with `over`).
//! - Sound: `clock_changed` (an event only): this machine is on another
//!   clock, or its clock was set. `voices_left_out` (`part`: whose sound): more sources sound
//!   at once than one sound is made of, the same with `over`. `sound_not_heard` (a problem
//!   only): a source's sound arrives, and for some seconds all of it was missing in the
//!   sounds made here that have it.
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
//! - After a crash (after_crash.rs, kept_program.rs): `back_on_air` (what was on air is
//!   again, but for its `missing`), `clock_not_set` (it is, though this computer's clock
//!   can't say how long after), `not_back_on_air` (it isn't, after several crashes in a row or
//!   too long after one; or the program is empty, its input gone), `was_running` (what isn't
//!   brought back by itself, for the host to `put_back`), `stream_started_again`,
//!   `recording_started_again` (in a new file), and
//!   `start_again_failed` (one that couldn't be, a problem while it is tried again; `waiting`,
//!   the number `start_again_cancel` lets it go by), the same with `over`.
//! - The inputs' own recordings (give_way.rs): `iso_reduced` (they take fewer pictures, so
//!   that the program keeps up), `iso_restored` (a step back, `over` with the last).

use super::setups::setting_name;
use super::{Service, hide_in_text};
#[cfg(feature = "ffmpeg")]
use crate::clips::PictureFailure;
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
            "delay_memory" => format!("{} MiB", d["delay_mb_most"].as_f64().unwrap_or(0.0)),
            _ => format!("{} MiB", d["held_mb_most"].as_f64().unwrap_or(0.0)),
        }
    );
    let f = json!({"input": i["id"], "label": name, "by": by,
                   "hold_ms": d["hold_ms"], "reached_ms": d["reached_ms"],
                   "held": d["held"], "held_mb": d["held_mb"],
                   "held_mb_most": d["held_mb_most"], "delay_mb_most": d["delay_mb_most"]});
    (text, f)
}

/// An input whose delays need more memory than this machine has free, if it is one: its text,
/// and its fields.
fn delay_needs_memory(i: &Value) -> Option<(String, Value)> {
    let d = &i["delay"];
    let short = d["needs_short_mb"].as_f64()?;
    let (name, needs) = (label(i), d["needs_mb"].as_f64().unwrap_or(0.0));
    let text = format!(
        "{name}: its delay needs {needs:.0} MiB of memory, {short:.0} MiB more than this machine \
         has free"
    );
    let f = json!({"input": i["id"], "label": name, "needs_mb": needs,
                   "needs_short_mb": short, "held_mb": d["held_mb"]});
    Some((text, f))
}

/// How long an input keeps more pictures on the GPU than it may before that is a problem, s (a
/// delay just set takes a moment to be read down).
const FILLS_GPU: f64 = 5.0;

/// An input that has kept more pictures on the GPU than it may for that long, if it is one: its
/// text, and its fields. `all`: what all inputs keep there (the state's `gpu_kept`).
fn delay_fills_gpu(i: &Value, all: &Value) -> Option<(String, Value)> {
    let d = &i["delay"];
    d["gpu_over_s"].as_f64().filter(|s| *s >= FILLS_GPU)?;
    let name = label(i);
    let mb = |v: &Value| v.as_f64().unwrap_or(0.0);
    let stuck = d["gpu_stuck"].as_u64().unwrap_or(0);
    let why = match stuck {
        0 => "they come faster than they are read into memory",
        _ => "they can't be read from there",
    };
    let text = format!(
        "{name}: its delayed pictures take {:.0} MiB on the GPU, more than they may ({:.0} MiB \
         for each input, {:.0} MiB for all): {why}",
        mb(&d["gpu_mb"]),
        mb(&d["gpu_mb_most"]),
        mb(&all["mb_most"])
    );
    let f = json!({"input": i["id"], "label": name, "gpu_mb": d["gpu_mb"],
                   "gpu_mb_most": d["gpu_mb_most"], "all_mb": all["mb"],
                   "all_mb_most": all["mb_most"], "gpu_stuck": stuck});
    Some((text, f))
}

/// An input whose delayed pictures are shown less often, for want of room on the GPU and of time
/// to read them from there, or because they can't be read, if it is one: its text, and its fields.
fn delay_thinned(i: &Value) -> Option<(String, Value)> {
    let d = &i["delay"];
    let one_in = d["one_in"].as_u64().filter(|n| *n > 1)?;
    let name = label(i);
    let stuck = d["gpu_stuck"].as_u64().unwrap_or(0);
    // (A single one that can't be read isn't why others are left out.)
    let why = match stuck {
        0 | 1 => "reading them from there would hold up the program",
        _ => "they can't be read from there (so it is with delay_memory: whole too)",
    };
    let text = format!(
        "{name}: delayed, one of {one_in} of its pictures is shown: all of them take more of the \
         GPU's memory than they may ({:.0} MiB), and {why}",
        d["gpu_mb_most"].as_f64().unwrap_or(0.0)
    );
    let f = json!({"input": i["id"], "label": name, "one_in": one_in,
                   "left_out": d["left_out"], "gpu_mb": d["gpu_mb"],
                   "gpu_mb_most": d["gpu_mb_most"], "gpu_stuck": stuck});
    Some((text, f))
}

/// The scenes with a picture delay that the independent mixes keep pictures of (the state's
/// `gpu_kept`), each as an input is in the state, for [`delay_thinned`] and [`delay_fills_gpu`];
/// with its mix's id.
fn mixes_delayed(st: &Value) -> Vec<(u64, Value)> {
    let named = |list: &Value, id: &Value, name: &str| {
        let of = list.as_array().into_iter().flatten();
        let of = of.filter(|i| i["id"] == *id);
        of.map(|i| s(i, name).to_owned()).find(|n| !n.is_empty())
    };
    let those = st["gpu_kept"]["mixes"].as_array().into_iter().flatten();
    let of = |m: &Value| {
        let (mix, scene) = (&m["mix"], &m["scene"]);
        let name = named(&st["mixes"], mix, "name").unwrap_or_else(|| mix.to_string());
        let label = named(&st["inputs"], scene, "label").unwrap_or_else(|| scene.to_string());
        let i = json!({"id": scene, "label": format!("{label} in the mix {name}"), "delay": {
            "gpu_mb": m["mb"], "gpu_mb_most": m["mb_most"], "gpu_stuck": m["stuck"],
            "gpu_over_s": m["over_s"], "one_in": m["one_in"], "left_out": m["left_out"]}});
        (mix.as_u64().unwrap_or(0), i)
    };
    those.map(of).collect()
}

/// What is wrong with the delayed pictures of `i` on the GPU, if anything is. (With fewer pictures
/// it may rest a little over what it may take: one thing to say.)
fn delay_on_gpu(i: &Value, all: &Value) -> Option<(&'static str, String, Value)> {
    if let Some((text, f)) = delay_thinned(i) {
        return Some(("delay_thinned", text, f));
    }
    let (text, f) = delay_fills_gpu(i, all)?;
    Some(("delay_fills_gpu", text, f))
}

/// How long after the program was last late for delayed pictures, or a picture last went missing
/// from its recordings, that stays a problem, s.
const COSTS_FOR: f64 = 30.0;

/// Pictures of an HDR program are missing from its recordings and streams (`m`: the state's
/// `hdr_left_out`; `path`: where they are made HDR), if they are: the text, and the fields.
fn hdr_pictures_missing(m: &Value, path: &str) -> Option<(String, Value)> {
    m["recorded_ago_s"].as_f64().filter(|s| *s <= COSTS_FOR)?;
    let n = m["recorded"].as_u64().unwrap_or(0);
    let why = match path {
        "cpu" => "made HDR on the CPU, which can't keep up",
        _ => "their sender can't keep up",
    };
    let text = format!(
        "the HDR program's recordings and streams miss pictures: {n} so far ({why}; a smaller \
         format or frame rate helps)"
    );
    Some((text, json!({"pictures": n, "hdr_path": path})))
}

/// The program pays for delayed pictures that are kept whole (`m`: the state's `delay_memory`), if
/// it does: the text, and the fields.
fn delay_costs_program(m: &Value) -> Option<(String, Value)> {
    m["late_ago_s"]
        .as_f64()
        .filter(|s| m["whole"] == true && *s <= COSTS_FOR)?;
    let frames = m["late_frames"].as_u64().unwrap_or(0);
    let text = format!(
        "the program pays for a delay: {frames} of its frames were late so far, as all delayed \
         pictures are kept (delay_memory: whole). More room for them on the GPU ({} MiB for each \
         input, {} MiB for all) or a shorter delay helps; with whole off the delay shows fewer \
         pictures instead",
        m["gpu_mb"].as_u64().unwrap_or(0),
        m["gpu_total_mb"].as_u64().unwrap_or(0)
    );
    let f = json!({"late_frames": frames, "gpu_mb_most": m["gpu_mb"],
                   "all_mb_most": m["gpu_total_mb"]});
    Some((text, f))
}

/// The sources of sound ([`Value`]s of the state's `audio.lane.sources`), each by its name on
/// the network, or its input's label where it has none.
fn sound_sources(st: &Value) -> BTreeMap<String, &Value> {
    let list = st["audio"]["lane"]["sources"].as_array();
    list.into_iter()
        .flatten()
        .map(|v| (source_name(v), v))
        .collect()
}

fn source_name(v: &Value) -> String {
    match s(v, "source") {
        "" => s(v, "label").to_owned(),
        name => name.to_owned(),
    }
}

/// A source of sound whose clock is not believed: its text and its fields, as a desk says it;
/// `was`: the problem told of it before. `None` for one that is right.
fn clock_wrong(v: &Value, was: Option<&Value>) -> Option<(String, Value)> {
    // (Its numbers are that old as they arrive: more than 0 is a clock that is behind.)
    let off = v["clock_off_ms"].as_f64()?;
    let (off_ms, way) = off_by(told_off(-off, was));
    let than = than(way);
    let mut f = clock_of(v);
    (f["off_ms"], f["way"]) = (json!(off_ms), json!(way));
    let name = s(&f, "label");
    let text = match v["way_or_clock_ms"].as_f64().filter(|_| off > 0.0) {
        _ if v["clock_looks_right"] == true => {
            let text = format!(
                "{name}: its clock looks right again; it is watched for a while before it is \
                 believed, and played by when its sound arrives until then"
            );
            f["looks_right"] = json!(true);
            text
        }
        // (Not known how long the way here takes: it may be that.)
        Some(allowed_ms) => {
            let text = format!(
                "{name}: its sound arrives {off_ms:.0} ms after its time: its clock is wrong, \
                 or its way here takes too long for the {allowed_ms:.0} ms allowed for; it is \
                 played by when it arrives"
            );
            f["allowed_ms"] = json!(allowed_ms);
            text
        }
        None => format!(
            "{name}: its clock is wrong, {off_ms:.0} ms {than} this machine's; it is played by \
             when its sound arrives"
        ),
    };
    Some((text, f))
}

/// How far off a clock is that is `ahead_ms` ahead (less than 0: behind), in whole ms, and
/// which way, for a text and its fields.
fn off_by(ahead_ms: f64) -> (f64, &'static str) {
    let way = if ahead_ms < 0.0 { "behind" } else { "ahead" };
    (ahead_ms.abs().round(), way)
}

/// How far off a clock is told to be that is found `ahead_ms` ahead, `was` being the problem
/// told of it before. What is found moves by some ms from look to look with how late the
/// sound comes: it is rounded (to 10 ms above 100 ms, else to 1 ms), and what was told
/// stands until it has moved by more than a tenth, or 5 ms.
fn told_off(ahead_ms: f64, was: Option<&Value>) -> f64 {
    let told = was.and_then(|p| {
        let ms = p["off_ms"].as_f64()?;
        Some(if s(p, "way") == "behind" { -ms } else { ms })
    });
    if let Some(told) = told
        && (ahead_ms - told).abs() <= (told.abs() / 10.0).max(5.0)
    {
        return told;
    }
    let step = if ahead_ms.abs() > 100.0 { 10.0 } else { 1.0 };
    (ahead_ms / step).round() * step
}

/// Which way a clock is off (`ahead`, `behind`), as it stands before the other's name.
fn than(way: &str) -> &str {
    if way == "ahead" { "ahead of" } else { way }
}

/// How far apart sources' clocks may be found and still count as off by the same, in ms (as
/// on a desk).
const ALIKE_MS: f64 = 20.0;

/// This machine's clock where that is what is wrong, by the same rule as a desk's: no source
/// that is heard is believed for its clock, and two or more are off by the same. One source
/// alone cannot tell. Its text and its fields; `was`: the problem told of it before.
fn clock_here_wrong(st: &Value, was: Option<&Value>) -> Option<(String, Value)> {
    let sources = sound_sources(st);
    let mut off: Vec<f64> = sources
        .values()
        .filter_map(|v| v["clock_off_ms"].as_f64())
        .collect();
    off.sort_by(f64::total_cmp);
    let (least, most) = (*off.first()?, *off.last()?);
    if off.len() < 2
        || most - least > ALIKE_MS
        || sources.values().any(|v| v["clock"] == "measured")
    {
        return None;
    }
    // (Their numbers old: it is this machine's clock that is ahead.)
    let middle = off[off.len() / 2];
    let (off_ms, way) = off_by(told_off(middle, was));
    let than = than(way);
    let mut f = json!({"off_ms": off_ms, "way": way, "sources": off.len()});
    let mut told = (sources.values()).filter(|v| v["clock_off_ms"].is_number());
    let text = if told.all(|v| v["clock_looks_right"] == true) {
        f["looks_right"] = json!(true);
        format!(
            "this machine's clock looks right again to all {} sources that say they share it; \
             it is watched for a while before they are believed, and they are played by when \
             their sound arrives until then",
            off.len()
        )
    } else {
        format!(
            "this machine's clock is wrong: {off_ms:.0} ms {than} all {} sources that say they \
             share it; they are played by when their sound arrives",
            off.len()
        )
    };
    Some((text, f))
}

/// The sounds made here that have more sources than voices, by name (the `program`, or a
/// side's): the text and the fields of each.
fn voices_left_out(st: &Value) -> BTreeMap<String, (String, Value)> {
    let lane = &st["audio"]["lane"];
    let sides = lane["sides"].as_array().into_iter().flatten();
    let all = std::iter::once(("program", lane)).chain(sides.map(|v| (s(v, "name"), v)));
    all.filter_map(|(part, v)| {
        let n = v["voices_left_out"].as_u64().filter(|&n| n > 0)?;
        let most = lane["voices_most"].as_u64().unwrap_or(0);
        let text = format!(
            "{part}: {n} more sources than the {most} that can sound at once; they are not \
             heard"
        );
        let f = json!({"part": part, "left_out": n, "most": most});
        Some((part.to_owned(), (text, f)))
    })
    .collect()
}

/// The sound of this machine is numbered by another clock than in the state before, or that
/// clock was set.
fn clock_changed(before: &Value, now: &Value) -> Option<Ev> {
    let of = |st: &Value| st["audio"]["lane"]["clock"]["changes"].as_u64();
    let times = of(now)?.checked_sub(of(before)?).filter(|&n| n > 0)?;
    let clock = &now["audio"]["lane"]["clock"];
    let step = match clock["step_ms"].as_f64() {
        Some(ms) => format!(", whose time is {ms:+} ms from the one before"),
        None => String::new(),
    };
    let which = match s(clock, "kind") {
        "site" => "the site's",
        _ => "its own",
    };
    Some((
        "clock_changed",
        "info",
        format!("this machine is on another clock now ({which}){step}; its sound goes on"),
        json!({"kind": clock["kind"], "step_ms": clock["step_ms"], "times": times}),
    ))
}

/// The program is mixed another way than in the state before (coded samples, or linear light).
fn mixing_changed(before: &Value, now: &Value) -> Option<Ev> {
    let of = |st: &Value, k: &str| st["mixing"][k].as_u64();
    let changed = of(now, "switches")? > of(before, "switches")?;
    let (from, to) = (s(&before["mixing"], "mode"), s(&now["mixing"], "mode"));
    let on_air = of(now, "changed_on_air")? > of(before, "changed_on_air")?;
    // (There and back between two looks: nothing to say, unless it was seen.)
    if !changed || (from == to && !on_air) {
        return None;
    }
    let how = match to {
        "linear" => "in linear light",
        _ => "on its coded samples",
    };
    let why = s(&now["mixing"], "why");
    let seen = match on_air {
        true => ", while it was on air: a transition looks different",
        false => "",
    };
    Some((
        "mixing_changed",
        if on_air { "warning" } else { "info" },
        format!("the program is mixed {how} now ({why}){seen}"),
        json!({"from": from, "to": to, "why": why, "on_air": on_air}),
    ))
}

/// What names a source of sound in an event: its name, its label, and its input where it is
/// one.
fn clock_of(v: &Value) -> Value {
    let source = source_name(v);
    let label = match s(v, "label") {
        "" => source.as_str(),
        label => label,
    };
    let mut f = json!({"source": source, "label": label});
    if !v["input"].is_null() {
        f["input"] = v["input"].clone();
    }
    f
}

/// The events from one state to the next (inputs, cameras, the desks' feeds, this machine's
/// clock changed).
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
    // Another clock on this machine.
    out.extend(clock_changed(before, now));
    out.extend(mixing_changed(before, now));
    // More sources than voices.
    let (vb, vn) = (voices_left_out(before), voices_left_out(now));
    for (part, (text, f)) in &vn {
        if !vb.contains_key(part) {
            out.push(("voices_left_out", "warning", text.clone(), f.clone()));
        }
    }
    for part in vb.keys().filter(|p| !vn.contains_key(*p)) {
        let f = json!({"part": part, "over": true});
        let text = format!("{part}: no source is left out any more");
        out.push(("voices_left_out", "ok", text, f));
    }
    out
}

/// What is wrong now in a state (the inputs, cameras, feeds and sources' clocks; the
/// service adds the streams', the engine's load and the sources gone).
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
    for (mix, i) in mixes_delayed(st) {
        if let Some((name, text, mut f)) = delay_on_gpu(&i, &st["gpu_kept"]) {
            f["mix"] = json!(mix);
            out.push(problem(name, "warning", &text, f));
        }
    }
    if let Some((text, f)) = delay_costs_program(&st["delay_memory"]) {
        out.push(problem("delay_costs_program", "warning", &text, f));
    }
    if let Some((text, f)) = hdr_pictures_missing(&st["hdr_left_out"], s(st, "hdr_path")) {
        out.push(problem("hdr_pictures_missing", "warning", &text, f));
    }
    for i in st["inputs"].as_array().into_iter().flatten() {
        if i["delay"]["cut_short"].is_string() {
            let (text, f) = delay_short(i);
            out.push(problem("delay_short", "warning", &text, f));
        }
        if let Some((text, f)) = delay_needs_memory(i) {
            out.push(problem("delay_needs_memory", "warning", &text, f));
        }
        if let Some((name, text, f)) = delay_on_gpu(i, &st["gpu_kept"]) {
            out.push(problem(name, "warning", &text, f));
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
        // (One that ended its player is said below.)
        let ended = |f: &Value| !m["list"].is_object() || f["path"] == failed["path"];
        let mut ends = m["player_failed"].as_array().into_iter().flatten();
        if error.is_empty() || ends.any(ended) {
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
    for (id, name, f) in clips_failed(st, &st["media"]) {
        let (level, text, fields) = clip_player_failed(id, &name, f);
        out.push(problem("clip_player_failed", level, &text, fields));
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
    for (text, f) in voices_left_out(st).into_values() {
        out.push(problem("voices_left_out", "warning", &text, f));
    }
    for v in sound_sources(st).into_values() {
        if v["not_heard"] == true {
            let f = clock_of(v);
            let text = format!(
                "{}: its sound arrives, but nothing of it is heard",
                s(&f, "label")
            );
            out.push(problem("sound_not_heard", "warning", &text, f));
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

/// Real-time priority refused to the sound threads of this program, `(granted, refused)`
/// asks so far ([`idn_common::rt::asks`]). Where some were given, the system does allow it:
/// a refusal then is a thread asked for in passing, which waits for no answer.
fn realtime_refused((granted, refused): (u64, u64)) -> Option<Value> {
    (refused > 0 && granted == 0).then(|| {
        problem(
            "realtime_refused",
            "warning",
            &format!(
                "the system refused the switcher's sound real-time priority: it runs, but its \
                 sound can break up while this computer is busy. {REFUSED_REMEDY}"
            ),
            json!({}),
        )
    })
}

/// What to do where real-time priority is refused.
#[cfg(target_os = "linux")]
const REFUSED_REMEDY: &str = "Give the account it runs as an rtprio limit of 61 or more \
     (/etc/security/limits.d, or LimitRTPRIO= in its service), or install RealtimeKit \
     (rtkit), then start the switcher again";
#[cfg(not(target_os = "linux"))]
const REFUSED_REMEDY: &str = "Let the account it runs as raise a program's priority (on \
     Windows, start the service \"Multimedia Class Scheduler\"), then start the switcher \
     again";

impl Service {
    /// What is wrong now (§S.37): in the state `s` (the inputs, cameras, feeds, streams),
    /// the saved settings and inputs not given back, the files not saved, the sources gone,
    /// the clocks that are wrong, the load.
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
        #[cfg(feature = "ffmpeg")]
        out.extend(picture_problems(
            &self.media.files.clips.picture_failures(Instant::now()),
        ));
        out.extend(self.not_started_again());
        out.extend(watched_problems(s, &self.streams.watch.lock_ok()));
        out.extend(realtime_refused(idn_common::rt::asks()));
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
    /// Each listed source's address as last seen, by name in small letters.
    addr_of: BTreeMap<String, String>,
    /// Sources are looked for in a site's list.
    pub site_list: bool,
    /// The engine's late frames at the last round, and the overload: since when, why,
    /// and when it last showed.
    late: Option<u64>,
    pub overloaded: Option<(Instant, &'static str)>,
    calm_since: Option<Instant>,
    /// Inputs gone or renamed now, for the problems: id → the problem.
    pub sources: BTreeMap<u64, Value>,
    /// The clocks that are wrong now, as told: this machine's, and each source's of sound by
    /// its name.
    clock_here: Option<Value>,
    source_clocks: BTreeMap<String, Value>,
    /// The stream inputs, by id.
    streams_in: BTreeMap<u64, StreamInSeen>,
    /// The files that ended their players, by input and path: the input's name, how many
    /// players each ended in all, and whether it was marked bad.
    clips: BTreeMap<(u64, String), (String, u64, bool)>,
    /// The picture files that ended the program reading them, by path: as `clips`.
    #[cfg(feature = "ffmpeg")]
    pictures: BTreeMap<String, (String, u64, bool)>,
}

/// What is said of `f`, a picture file that ended the program reading it, or whose program
/// can't run: its level, text and fields. (Its name alone: its folder is nobody's business.)
#[cfg(feature = "ffmpeg")]
fn picture_failed(f: &PictureFailure) -> (&'static str, String, Value) {
    let (name, error) = (&f.name, &f.error);
    let (level, text) = match (f.bad, f.deaths) {
        // (Marked bad before: `error` says all there is.)
        (true, 0) => ("error", format!("picture {name}: {error}")),
        (true, n) => (
            "error",
            format!(
                "picture {name}: {error}, {n} times: it isn't read until it changes or is asked for again"
            ),
        ),
        (false, _) => ("warning", format!("picture {name}: {error}")),
    };
    let fields = json!({"file": name, "error": error, "deaths": f.deaths, "bad": f.bad});
    (level, text, fields)
}

/// `failed` as problems.
#[cfg(feature = "ffmpeg")]
fn picture_problems(failed: &[PictureFailure]) -> Vec<Value> {
    let one = |f| {
        let (level, text, fields) = picture_failed(f);
        problem("picture_failed", level, &text, fields)
    };
    failed.iter().map(one).collect()
}

/// The files of `media` (the state's, by input) that ended their players: the input, its
/// name, and the failure as the state has it.
fn clips_failed<'a>(st: &Value, media: &'a Value) -> Vec<(u64, String, &'a Value)> {
    let mut out = Vec::new();
    for (id, m) in media.as_object().into_iter().flatten() {
        let Ok(id) = id.parse::<u64>() else { continue };
        for f in m["player_failed"].as_array().into_iter().flatten() {
            let mut all = st["inputs"].as_array().into_iter().flatten();
            let name = all.find(|i| i["id"].as_u64() == Some(id)).map(label);
            let name = name.filter(|l| !l.is_empty());
            out.push((id, name.unwrap_or_else(|| format!("input {id}")), f));
        }
    }
    out
}

/// What is said of `f`, a file that ended the player of input `id` ([`clips_failed`]): its
/// level, text and fields.
fn clip_player_failed(id: u64, name: &str, f: &Value) -> (&'static str, String, Value) {
    let (path, error) = (s(f, "path"), s(f, "error"));
    let deaths = f["deaths"].as_u64().unwrap_or(0);
    let (level, text) = if f["bad"] == true {
        // (One marked bad by another input: `error` says all there is.)
        let text = match deaths {
            0 => format!("{name}: {path}: {error}"),
            _ => format!(
                "{name}: {path} ended its player {deaths} times ({error}): it isn't played until it changes or is started by hand"
            ),
        };
        ("error", text)
    } else if deaths == 0 {
        ("warning", format!("{name}: {path}: {error}; tried again"))
    } else {
        let text = format!("{name}: {path}: {error}; it is started again");
        ("warning", text)
    };
    let fields = json!({"input": id, "label": name, "path": path, "error": error,
        "deaths": deaths, "bad": f["bad"] == true});
    (level, text, fields)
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
    /// Network inputs' sources gone from the network (not connected and not listed for
    /// [`GONE_AFTER`]) or renamed (another name at the same address); `listed`: every source
    /// with its address, `None` while the list isn't read yet. An input still connected is
    /// never gone, listed or not: its source may be announced nowhere this switcher looks, or
    /// the list itself is missing (the Discovery Server away). Names are the same in any case,
    /// as where a source is looked for by its name.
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
        let names: BTreeSet<String> = listed.iter().map(|(n, _)| n.to_lowercase()).collect();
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
            let key = src.to_lowercase();
            let here = names.contains(&key);
            // Renamed: its last address is listed under another name.
            let renamed = self
                .addr_of
                .get(&key)
                .filter(|a| !here && !a.is_empty())
                .and_then(|a| listed.iter().find(|(_, x)| x == a))
                .map(|(n, _)| n.clone());
            let connected = i["connected"] == true;
            // (With no list, what was said of a new name still stands.)
            let was_renamed = |p: &Value| s(p, "problem") == "renamed";
            if connected && listed.is_empty() && self.sources.get(id).is_some_and(was_renamed) {
                continue;
            }
            if here || (connected && renamed.is_none()) {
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
            let e = self
                .unlisted
                .entry(*id)
                .or_insert_with(|| (src.to_owned(), now, false));
            if e.2 || now.duration_since(e.1) < GONE_AFTER {
                continue;
            }
            e.2 = true;
            let (ev, text, f) = match &renamed {
                Some(to) => (
                    "renamed",
                    format!("{src} is now named {to}: the input still asks for the old name"),
                    json!({"input": id, "source": src, "to": to}),
                ),
                // (Never listed while this watched: nothing that was there and went.)
                None if self.site_list && !self.addr_of.contains_key(&key) => {
                    let also = match st["mdns_fallback"] == true {
                        true => ": it is looked for on the local network",
                        false => "",
                    };
                    (
                        "gone",
                        format!("the site has no source named {src}{also}"),
                        json!({"input": id, "source": src}),
                    )
                }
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
            self.addr_of.insert(n.to_lowercase(), a.clone());
        }
        // Bounded: names not listed now let go past 4096.
        if self.addr_of.len() > 4096 {
            self.addr_of.retain(|n, _| names.contains(n));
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

    /// The files of `media` that ended their players: an event for each player ended, one
    /// that the file is marked bad, and one that it is over.
    pub fn clips(&mut self, st: &Value, media: &Value) -> Vec<Ev> {
        let mut out = Vec::new();
        let now = clips_failed(st, media);
        self.clips.retain(|(id, path), (name, _, _)| {
            let there = now.iter().any(|(i, _, f)| i == id && s(f, "path") == path);
            // (An input taken out is no file that plays again.)
            if !there && media[id.to_string()].is_object() {
                let f = json!({"input": id, "label": name, "path": path, "over": true});
                let text = format!("{name}: {path}: its player runs again");
                out.push(("clip_player_failed", "ok", text, f));
            }
            there
        });
        for (id, name, f) in now {
            let (all, bad) = (f["all"].as_u64().unwrap_or(0), f["bad"] == true);
            let key = (id, s(f, "path").to_owned());
            let was = self.clips.insert(key, (name.clone(), all, bad));
            if was.is_none_or(|(_, a, b)| a != all || b != bad) {
                let (level, text, fields) = clip_player_failed(id, &name, f);
                out.push(("clip_player_failed", level, text, fields));
            }
        }
        out
    }

    /// The picture files that ended the program reading them: an event for each it ended, one
    /// that the file is marked bad, and one that it is over (it can be read, or nobody wants
    /// it any more).
    #[cfg(feature = "ffmpeg")]
    pub fn pictures(&mut self, failed: &[PictureFailure]) -> Vec<Ev> {
        let mut out = Vec::new();
        self.pictures.retain(|path, (name, _, _)| {
            let there = failed.iter().any(|f| f.path == *path);
            if !there {
                let text = format!("picture {name}: no longer a problem");
                let f = json!({"file": name, "over": true});
                out.push(("picture_failed", "ok", text, f));
            }
            there
        });
        for f in failed {
            let now = (f.name.clone(), f.all, f.bad);
            let was = self.pictures.insert(f.path.clone(), now);
            if was.is_none_or(|(_, all, bad)| all != f.all || bad != f.bad) {
                let (level, text, fields) = picture_failed(f);
                out.push(("picture_failed", level, text, fields));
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

    /// This machine's clock and the clocks of the sources of sound, in the state `st`: one
    /// found wrong is told once, and the problem's figures follow. While it is this machine's
    /// that is wrong, none of the sources' is.
    pub fn clocks(&mut self, st: &Value) -> Vec<Ev> {
        const SOURCE: &str = "source_clock_wrong";
        const HERE: &str = "clock_here_wrong";
        let mut out: Vec<Ev> = Vec::new();
        let here = clock_here_wrong(st, self.clock_here.as_ref());
        let is_here = here.is_some();
        if let Some((text, f)) = here {
            let p = problem(HERE, "warning", &text, f.clone());
            if self.clock_here.replace(p).is_none() {
                out.push((HERE, "warning", text, f));
            }
        } else if self.clock_here.take().is_some() {
            out.push((
                HERE,
                "ok",
                "this machine's clock no longer differs from all its sources'".to_owned(),
                json!({"over": true}),
            ));
        }
        let sources = sound_sources(st);
        // (One that is gone: not right again, only forgotten.)
        self.source_clocks
            .retain(|name, _| sources.contains_key(name));
        for (name, v) in sources {
            let was = self.source_clocks.get(&name);
            if let Some((text, f)) = clock_wrong(v, was).filter(|_| !is_here) {
                let p = problem(SOURCE, "warning", &text, f.clone());
                if self.source_clocks.insert(name, p).is_none() {
                    out.push((SOURCE, "warning", text, f));
                }
            } else if self.source_clocks.remove(&name).is_some() {
                let mut f = clock_of(v);
                let name = s(&f, "label");
                let text = if is_here {
                    format!("{name}: it is this machine's clock that is wrong, not its own")
                } else {
                    format!("{name}: its clock is right again")
                };
                f["over"] = json!(true);
                out.push((SOURCE, "ok", text, f));
            }
        }
        out
    }

    /// What is wrong now of what it watches: the sources gone or renamed, the clocks, the
    /// overload.
    fn problems(&self) -> Vec<Value> {
        let mut out: Vec<Value> = self.sources.values().cloned().collect();
        out.extend(self.clock_here.iter().cloned());
        out.extend(self.source_clocks.values().cloned());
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
        let st = state(Some("connection timed out"), 0, false, 0, 0.0);
        let other = [("X (Y)".to_owned(), "10.0.0.9:5961".to_owned())];
        w.sources(&st, Some(&other), t0);
        w.sources(&st, Some(&other), t0 + Duration::from_secs(11));
        assert_eq!(
            told(&w.problems()),
            (vec!["gone"], "BOOTH (Cam 1) isn't on the network any more")
        );
    }

    /// A source the site's list never had isn't one that went away: the text says what is so.
    /// One it had, or that was on the local network, is gone from there.
    #[test]
    fn a_source_the_site_never_had_is_said_so() {
        let t0 = Instant::now();
        let after = t0 + Duration::from_secs(11);
        let mut st = state(Some("connection timed out"), 0, false, 0, 0.0);
        let other = [("X (Y)".to_owned(), "10.0.0.9:5961".to_owned())];
        for (fallback, text) in [
            (false, "the site has no source named BOOTH (Cam 1)"),
            (
                true,
                "the site has no source named BOOTH (Cam 1): it is looked for on the local network",
            ),
        ] {
            st["mdns_fallback"] = json!(fallback);
            let mut w = Watcher {
                site_list: true,
                ..Watcher::default()
            };
            w.sources(&st, Some(&other), t0);
            w.sources(&st, Some(&other), after);
            assert_eq!(told(&w.problems()), (vec!["gone"], text));
        }
        let mut w = Watcher {
            site_list: true,
            ..Watcher::default()
        };
        let had = [("BOOTH (Cam 1)".to_owned(), "10.0.0.5:5961".to_owned())];
        w.sources(&st, Some(&had), t0);
        w.sources(&st, Some(&other), t0);
        w.sources(&st, Some(&other), after);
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

    /// A file that ends its player is said once for each one it ends, then as marked bad, then
    /// as over; meanwhile it is a problem that names it, and not `file_failed` too.
    #[test]
    fn a_file_that_ends_its_player_is_said() {
        let st = |failed: Value| {
            json!({"inputs": [{"id": 6, "label": "Clip"}], "media": {"6": {
                "path": "v/x.mp4", "state": "failed", "error": "its player ended (signal: 11)",
                "player_failed": failed,
            }}})
        };
        let f = |deaths: u64, bad: bool| {
            json!([{"path": "v/x.mp4", "error": "its player ended (signal: 11)",
                "deaths": deaths, "all": deaths, "bad": bad}])
        };
        let mut w = Watcher::default();
        let mut round = |s: &Value| w.clips(s, &s["media"]);
        let once = st(f(1, false));
        let e = round(&once);
        assert_eq!(names(&e), ["clip_player_failed"]);
        assert_eq!((e[0].1, &e[0].3["bad"]), ("warning", &json!(false)));
        assert!(
            e[0].2.starts_with("Clip: v/x.mp4: its player ended"),
            "{}",
            e[0].2
        );
        assert!(round(&once).is_empty(), "said already");
        assert_eq!(round(&st(f(2, false))).len(), 1);
        let bad = st(f(3, true));
        let e = round(&bad);
        assert_eq!(
            (e.len(), e[0].1, &e[0].3["deaths"]),
            (1, "error", &json!(3))
        );
        assert!(
            e[0].2.contains("isn't played until it changes"),
            "{}",
            e[0].2
        );
        let p = problems(&bad);
        assert_eq!(told(&p).0, ["clip_player_failed"]);
        assert_eq!(
            (&p[0]["path"], &p[0]["input"]),
            (&json!("v/x.mp4"), &json!(6))
        );
        let e = round(&st(Value::Null));
        assert_eq!((e.len(), e[0].1, &e[0].3["over"]), (1, "ok", &json!(true)));
        // Its input taken out: nothing more is said.
        round(&once);
        assert!(round(&json!({"inputs": [], "media": {}})).is_empty());
    }

    /// A picture that ends its program is said once for each one it ends, then as marked bad,
    /// then as over, by its file's name and never its folder.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn a_picture_that_ends_its_program_is_said() {
        let f =
            |deaths: u32, bad: bool| [PictureFailure::for_test("/srv/media/logo.png", deaths, bad)];
        let mut w = Watcher::default();
        let e = w.pictures(&f(1, false));
        assert_eq!((names(&e), e[0].1), (vec!["picture_failed"], "warning"));
        assert_eq!(e[0].3["file"], "logo.png");
        assert!(w.pictures(&f(1, false)).is_empty(), "said already");
        let e = w.pictures(&f(3, true));
        assert_eq!(
            (e.len(), e[0].1, &e[0].3["bad"]),
            (1, "error", &json!(true))
        );
        let p = picture_problems(&f(3, true));
        assert_eq!(told(&p).0, ["picture_failed"]);
        for said in [e[0].2.as_str(), p[0]["text"].as_str().unwrap()] {
            assert!(!said.contains("/srv"), "{said}");
        }
        let e = w.pictures(&[]);
        assert_eq!((e.len(), e[0].1, &e[0].3["over"]), (1, "ok", &json!(true)));
        assert!(w.pictures(&[]).is_empty());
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

    /// Real-time priority refused to every sound thread that asked is a problem, with what
    /// to do; none asked, or some given, is none.
    #[test]
    fn real_time_priority_refused_is_a_problem() {
        assert_eq!(realtime_refused((0, 0)), None);
        assert_eq!(realtime_refused((3, 0)), None);
        assert_eq!(realtime_refused((1, 2)), None);
        let p = realtime_refused((0, 2)).unwrap();
        assert_eq!(told(std::slice::from_ref(&p)).0, ["realtime_refused"]);
        assert_eq!(p["level"], "warning");
        assert!(s(&p, "text").contains("start the switcher again"), "{p}");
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

    /// A state with these sources of sound.
    fn with_sources(sources: Value) -> Value {
        json!({"audio": {"lane": {"sources": sources}}})
    }

    /// A source whose clock isn't believed is told once and is a problem while it lasts, its
    /// numbers as they are now; right again is told, gone is not.
    #[test]
    fn a_source_with_a_wrong_clock_is_a_problem() {
        let st = |cam: Option<f64>, desk: Option<f64>| {
            with_sources(json!([
                {"input": 3, "source": "STAGE (Cam)", "label": "Wide", "clock_off_ms": cam},
                {"source": "FOH (Mix)", "label": "Mix", "clock_off_ms": desk},
            ]))
        };
        let mut w = Watcher::default();
        assert!(w.clocks(&st(None, None)).is_empty());
        let e = w.clocks(&st(Some(600.4), Some(-3000.0)));
        assert_eq!(names(&e), ["source_clock_wrong", "source_clock_wrong"]);
        assert_eq!(
            e[0].3,
            json!({"source": "FOH (Mix)", "label": "Mix", "off_ms": 3000.0, "way": "ahead"})
        );
        assert_eq!(
            e[1].3,
            json!({"source": "STAGE (Cam)", "label": "Wide", "input": 3, "off_ms": 600.0,
                   "way": "behind"})
        );
        assert!(e[0].2.contains("3000 ms ahead of this machine's"));
        assert!(
            e[1].2
                .contains("Wide: its clock is wrong, 600 ms behind this machine's")
        );
        let told_once = w.clocks(&st(Some(700.0), Some(-3000.0)));
        assert!(told_once.is_empty(), "told once");
        let p = w.problems();
        assert_eq!(p.len(), 2);
        assert_eq!(p[1]["problem"], "source_clock_wrong");
        assert_eq!(p[1]["off_ms"], json!(700.0), "its figure follows");
        let e = w.clocks(&st(None, Some(-3000.0)));
        assert_eq!((names(&e), e[0].1), (vec!["source_clock_wrong"], "ok"));
        assert_eq!(
            (&e[0].3["input"], &e[0].3["over"]),
            (&json!(3), &json!(true))
        );
        // With the sources gone: nothing.
        assert_eq!(w.problems().len(), 1);
        assert!(w.clocks(&json!({"audio": {"lane": null}})).is_empty());
        assert!(w.problems().is_empty());
    }

    /// What is told of a wrong clock can be read: a round figure that stands still while the
    /// source's lateness moves by a few milliseconds from round to round, and moves with the
    /// clock.
    #[test]
    fn the_figure_of_a_wrong_clock_stands_still() {
        let mut w = Watcher::default();
        let mut told = |off_ms: f64, allowed_ms: Option<f64>| {
            w.clocks(&with_sources(json!([
                {"source": "STAGE (Cam)", "label": "Wide", "clock_off_ms": off_ms,
                 "way_or_clock_ms": allowed_ms},
            ])));
            w.problems().remove(0)
        };
        let first = told(503.4, None);
        assert_eq!(first["off_ms"], json!(500.0));
        for off_ms in [505.0, 508.9, 499.1, 512.0, 545.0] {
            assert_eq!(told(off_ms, None), first, "{off_ms}");
        }
        assert_eq!(told(566.0, None)["off_ms"], json!(570.0));
        // A little one: to the millisecond, and 5 ms count.
        assert_eq!(told(22.6, None)["off_ms"], json!(23.0));
        assert_eq!(told(27.9, None)["off_ms"], json!(23.0));
        assert_eq!(told(28.2, None)["off_ms"], json!(28.0));
        // The other way.
        let ahead = told(-250.0, Some(50.0));
        assert_eq!(
            (&ahead["way"], &ahead["off_ms"]),
            (&json!("ahead"), &json!(250.0))
        );
        assert!(
            ahead.get("allowed_ms").is_none(),
            "sound that is early has no long way"
        );
    }

    /// A clock that was set right is told as being watched until it is believed, a source's
    /// or this machine's, as a desk tells it.
    #[test]
    fn a_clock_that_looks_right_again_is_told_as_that() {
        let one = |label: &str, off_ms: f64, looks_right: bool| {
            json!({"source": label, "label": label, "clock": "not_believed",
                   "clock_off_ms": off_ms, "clock_looks_right": looks_right})
        };
        let mut w = Watcher::default();
        w.clocks(&with_sources(json!([one("Wide", 1000.0, false)])));
        assert!(w.problems()[0].get("looks_right").is_none());
        let e = w.clocks(&with_sources(json!([one("Wide", 2.0, true)])));
        assert!(e.is_empty(), "no event of its own");
        let p = w.problems();
        assert_eq!((p.len(), &p[0]["looks_right"]), (1, &json!(true)));
        assert_eq!(
            p[0]["text"],
            "Wide: its clock looks right again; it is watched for a while before it is \
             believed, and played by when its sound arrives until then"
        );
        for right in [false, true] {
            let both = json!([one("Wide", 2.0, true), one("Mix", 3.0, right)]);
            w.clocks(&with_sources(both));
            let p = w.problems();
            assert_eq!(p[0]["problem"], "clock_here_wrong");
            assert_eq!(p[0]["looks_right"] == true, right, "{p:?}");
        }
    }

    /// Not known how long a source's way here takes: both that may be wrong are named, as a
    /// desk names them.
    #[test]
    fn a_long_way_or_a_wrong_clock_are_both_named() {
        let st = with_sources(json!([
            {"source": "STAGE (Cam)", "label": "Wide", "clock_off_ms": 96.0,
             "way_or_clock_ms": 50.0},
        ]));
        let e = Watcher::default().clocks(&st);
        assert_eq!(
            e[0].2,
            "Wide: its sound arrives 96 ms after its time: its clock is wrong, or its way here \
             takes too long for the 50 ms allowed for; it is played by when it arrives"
        );
        assert_eq!(
            e[0].3,
            json!({"source": "STAGE (Cam)", "label": "Wide", "off_ms": 96.0, "way": "behind",
                   "allowed_ms": 50.0})
        );
    }

    /// All sources off by the same: this machine's clock is the problem, and no source's; a
    /// source's told before is over with it.
    #[test]
    fn a_wrong_clock_here_is_told_as_that() {
        let st = |cam: Option<f64>, desk: Option<f64>| {
            let clock = |off: Option<f64>| off.map_or("measured", |_| "not_believed");
            with_sources(json!([
                {"input": 3, "source": "STAGE (Cam)", "label": "Wide", "clock_off_ms": cam,
                 "clock": clock(cam)},
                {"source": "FOH (Mix)", "label": "Mix", "clock_off_ms": desk,
                 "clock": clock(desk)},
            ]))
        };
        let mut w = Watcher::default();
        assert_eq!(
            names(&w.clocks(&st(Some(3000.0), None))),
            ["source_clock_wrong"]
        );
        let all = st(Some(3000.0), Some(3004.0));
        let e = w.clocks(&all);
        assert_eq!(names(&e), ["clock_here_wrong", "source_clock_wrong"]);
        assert_eq!((e[0].1, e[1].1), ("warning", "ok"));
        // The sources look old: the clock here is ahead.
        assert_eq!(
            e[0].3,
            json!({"off_ms": 3000.0, "way": "ahead", "sources": 2})
        );
        assert!(w.clocks(&all).is_empty(), "told once");
        let p = w.problems();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0]["problem"], "clock_here_wrong");
        let e = w.clocks(&st(None, None));
        assert_eq!((names(&e), e[0].1), (vec!["clock_here_wrong"], "ok"));
        assert!(w.problems().is_empty());
        // Off by unlike amounts: each its own.
        w.clocks(&st(Some(3000.0), Some(-3000.0)));
        assert_eq!(w.problems().len(), 2);
    }

    /// Another way of mixing is told once; as a warning only where it was seen.
    #[test]
    fn another_way_of_mixing_is_told_once() {
        let st = |mode: &str, switches: u64, on_air: u64| {
            json!({"mixing": {"mode": mode, "why": "set so", "switches": switches,
                "changed_on_air": on_air}})
        };
        let (coded, linear) = (st("coded", 0, 0), st("linear", 1, 0));
        assert!(transitions(&Value::Null, &linear).is_empty());
        assert!(transitions(&linear, &linear).is_empty());
        let e = transitions(&coded, &linear);
        assert_eq!((names(&e), e[0].1), (vec!["mixing_changed"], "info"));
        assert_eq!(e[0].3["from"], "coded");
        assert_eq!(e[0].3["to"], "linear");
        assert_eq!(e[0].3["on_air"], false);
        let e = transitions(&linear, &st("coded", 2, 1));
        assert_eq!((names(&e), e[0].1), (vec!["mixing_changed"], "warning"));
        assert_eq!(e[0].3["on_air"], true);
    }

    /// Another clock on this machine is told once, with by how much its time differs.
    #[test]
    fn another_clock_here_is_told_once() {
        let st = |changes: u64, step: Option<f64>| {
            json!({"audio": {"lane": {"clock":
                {"kind": "site", "changes": changes, "step_ms": step}}}})
        };
        let (first, then) = (st(0, None), st(1, Some(2000.0)));
        assert!(transitions(&Value::Null, &then).is_empty());
        let e = transitions(&first, &then);
        assert_eq!((names(&e), e[0].1), (vec!["clock_changed"], "info"));
        assert_eq!(
            e[0].3,
            json!({"kind": "site", "step_ms": 2000.0, "times": 1})
        );
        assert!(e[0].2.contains("+2000 ms"), "{}", e[0].2);
        assert!(transitions(&then, &then).is_empty());
        assert!(problems(&then).is_empty());
    }

    /// More sources than voices, in the program and beside it: a problem for each sound while
    /// it lasts, with how many.
    #[test]
    fn sources_left_out_are_a_problem() {
        let st = |program: u64, monitor: u64| {
            json!({"audio": {"lane": {"voices_left_out": program, "voices_most": 32,
                "sides": [{"name": "monitor", "voices_left_out": monitor}]}}})
        };
        assert!(problems(&st(0, 0)).is_empty());
        let e = transitions(&st(0, 0), &st(3, 1));
        assert_eq!(names(&e), ["voices_left_out", "voices_left_out"]);
        assert_eq!(
            e[1].3,
            json!({"part": "program", "left_out": 3, "most": 32})
        );
        assert!(transitions(&st(3, 1), &st(4, 1)).is_empty(), "told once");
        assert_eq!(problems(&st(4, 1)).len(), 2);
        let e = transitions(&st(4, 1), &st(4, 0));
        assert_eq!(e[0].3, json!({"part": "monitor", "over": true}));
    }

    /// A source whose sound arrives and isn't heard: a problem that names it, while it lasts.
    #[test]
    fn a_source_that_is_not_heard_is_a_problem() {
        let st = |not_heard: bool| {
            with_sources(json!([
                {"input": 3, "source": "STAGE (Cam)", "label": "Wide", "not_heard": not_heard},
                {"source": "FOH (Mix)", "label": "Mix", "not_heard": false},
            ]))
        };
        assert!(problems(&st(false)).is_empty());
        let p = problems(&st(true));
        assert_eq!((p.len(), &p[0]["problem"]), (1, &json!("sound_not_heard")));
        assert_eq!(
            (&p[0]["input"], &p[0]["source"], &p[0]["label"]),
            (&json!(3), &json!("STAGE (Cam)"), &json!("Wide"))
        );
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
        // A delay input's, by the memory set for that.
        let mut late = st(Some("delay_memory"), 1250);
        late["inputs"][0]["delay"]["delay_mb_most"] = json!(512.0);
        let e = transitions(&full, &late);
        assert_eq!(e[0].3["by"].as_str(), Some("delay_memory"));
        assert!(e[0].2.contains("512 MiB"), "{}", e[0].2);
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

    /// A delay that needs more memory than the machine has free: a problem as soon as it is
    /// set, with how much.
    #[test]
    fn a_delay_without_the_memory_is_a_problem() {
        let st = |short: Value| {
            json!({"inputs": [{"id": 4, "label": "Wide", "source": {"colour": "#000000"},
                "delay": {"held_mb": 40.0, "needs_mb": 7168.0, "needs_short_mb": short,
                          "cut_short": null}}], "feeds": []})
        };
        assert!(problems(&st(Value::Null)).is_empty());
        let p = problems(&st(json!(1500.0)));
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0]["problem"], "delay_needs_memory");
        assert_eq!(
            (&p[0]["input"], &p[0]["level"]),
            (&json!(4), &json!("warning"))
        );
        let text = p[0].to_string();
        assert!(
            text.contains("7168 MiB") && text.contains("1500 MiB"),
            "{text}"
        );
    }

    /// An input that keeps more on the GPU than it may: a problem once that has lasted, and why;
    /// none before, and none once it is over.
    #[test]
    fn a_delay_that_fills_the_gpu_is_a_problem() {
        let st = |over: Value, stuck: u32| {
            json!({"inputs": [{"id": 4, "label": "Wide", "source": {"colour": "#000000"},
                "delay": {"gpu_mb": 640.0, "gpu_mb_most": 512.0, "gpu_stuck": stuck,
                          "gpu_over_s": over, "cut_short": null}}],
                "gpu_kept": {"mb": 900.0, "mb_most": 1024.0}, "feeds": []})
        };
        assert!(problems(&st(Value::Null, 0)).is_empty());
        assert!(problems(&st(json!(1.5), 0)).is_empty());
        let p = problems(&st(json!(5.0), 0));
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0]["problem"], "delay_fills_gpu");
        assert_eq!(p[0]["all_mb_most"], json!(1024.0));
        let text = p[0].to_string();
        assert!(
            text.contains("640 MiB") && text.contains("come faster"),
            "{text}"
        );
        let text = problems(&st(json!(60.0), 2))[0].to_string();
        assert!(text.contains("can't be read"), "{text}");
    }

    /// A mix's scene with a picture delay that keeps more on the GPU than it may, or shows fewer
    /// pictures: the same problems, with the mix and the scene named, beside none for the scene's
    /// own input.
    #[test]
    fn a_mixs_scene_that_fills_the_gpu_is_a_problem() {
        let st = |over: Value, one_in: u32| {
            json!({"inputs": [{"id": 7, "label": "Wide", "source": "scene", "delay": {}}],
                "mixes": [{"id": 3, "name": "Vertical"}], "feeds": [],
                "gpu_kept": {"mb": 900.0, "mb_most": 1024.0, "mixes": [{"mix": 3, "scene": 7,
                    "mb": 640.0, "mb_most": 512.0, "stuck": 0, "over_s": over,
                    "one_in": one_in, "left_out": 0}]}})
        };
        assert!(problems(&st(Value::Null, 1)).is_empty());
        assert!(problems(&st(json!(1.5), 1)).is_empty());
        for (one_in, name) in [(1, "delay_fills_gpu"), (4, "delay_thinned")] {
            let p = problems(&st(json!(5.0), one_in));
            assert_eq!(p.len(), 1, "{p:?}");
            assert_eq!(p[0]["problem"], name);
            assert_eq!((&p[0]["mix"], &p[0]["input"]), (&json!(3), &json!(7)));
            let text = p[0].to_string();
            assert!(text.contains("Wide in the mix Vertical"), "{text}");
        }
    }

    /// An input whose delayed pictures are shown less often: a problem for as long as that is so,
    /// with how many are, and why; that it keeps a little more than it may on the GPU isn't said
    /// beside it.
    #[test]
    fn a_delay_that_shows_fewer_pictures_is_a_problem() {
        let st = |one_in: u32, stuck: u32| {
            json!({"inputs": [{"id": 4, "label": "Wide", "source": {"colour": "#000000"},
                "delay": {"gpu_mb": 290.0, "gpu_mb_most": 256.0, "one_in": one_in,
                          "gpu_over_s": (one_in > 1).then_some(60.0),
                          "gpu_stuck": stuck, "left_out": 120, "cut_short": null}}],
                "feeds": []})
        };
        assert!(problems(&st(1, 0)).is_empty());
        let p = problems(&st(3, 0));
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0]["problem"], "delay_thinned");
        assert_eq!(
            (&p[0]["one_in"], &p[0]["left_out"]),
            (&json!(3), &json!(120))
        );
        let text = p[0].to_string();
        assert!(
            text.contains("one of 3") && text.contains("256 MiB"),
            "{text}"
        );
        assert!(text.contains("would hold up the program"), "{text}");
        let p = problems(&st(3, 2));
        assert_eq!((p.len(), &p[0]["gpu_stuck"]), (1, &json!(2)));
        let text = p[0].to_string();
        assert!(text.contains("can't be read"), "{text}");
    }

    /// The program's frames late for delayed pictures that are kept whole: a problem for a while
    /// after the last one; none where the delay pays.
    #[test]
    fn a_program_that_pays_for_a_delay_is_a_problem() {
        let st = |whole: bool, ago: Value| {
            json!({"inputs": [], "feeds": [], "delay_memory": {"whole": whole,
                "gpu_mb": 512, "gpu_total_mb": 2048, "late_frames": 7, "late_ago_s": ago}})
        };
        assert!(problems(&st(true, Value::Null)).is_empty());
        assert!(problems(&st(false, json!(1.0))).is_empty());
        assert!(problems(&st(true, json!(31.0))).is_empty());
        let p = problems(&st(true, json!(1.0)));
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0]["problem"], "delay_costs_program");
        assert_eq!(p[0]["late_frames"], json!(7));
        let text = p[0].to_string();
        assert!(text.contains("the program pays for a delay"), "{text}");
    }

    /// Pictures of an HDR program missing from its recording: a problem for a while after the
    /// last one; none for those only receivers missed.
    #[test]
    fn pictures_missing_from_an_hdr_recording_are_a_problem() {
        let st = |recorded: u64, ago: Value| {
            json!({"inputs": [], "feeds": [], "hdr_path": "cpu", "hdr_left_out":
                {"pictures": 12, "recorded": recorded, "recorded_ago_s": ago}})
        };
        assert!(problems(&st(0, Value::Null)).is_empty());
        assert!(problems(&st(3, json!(31.0))).is_empty());
        let p = problems(&st(3, json!(1.0)));
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0]["problem"], "hdr_pictures_missing");
        assert_eq!(
            (&p[0]["pictures"], &p[0]["hdr_path"]),
            (&json!(3), &json!("cpu"))
        );
        let text = p[0].to_string();
        assert!(text.contains("miss pictures: 3"), "{text}");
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

    /// A source not connected and not listed for 10 s is gone; one listed under another name
    /// at its address was renamed; listed again, it is back.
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
        let lost = state(Some("connection timed out"), 0, false, 0, 0.0);
        w.sources(&lost, Some(&other), t0);
        assert_eq!(
            names(&w.sources(&lost, Some(&other), t0 + Duration::from_secs(11))),
            ["gone"]
        );
        // The only source there was: gone as well, from an empty list, once it is no longer
        // connected.
        let mut w = Watcher::default();
        assert!(w.sources(&st, Some(&listed), t0).is_empty());
        let after = |s: u64| t0 + Duration::from_secs(s);
        assert!(w.sources(&st, Some(&[]), after(2)).is_empty());
        assert!(w.sources(&st, Some(&[]), after(20)).is_empty(), "connected");
        assert!(w.sources(&lost, Some(&[]), after(21)).is_empty());
        assert_eq!(names(&w.sources(&lost, Some(&[]), after(32))), ["gone"]);
        assert_eq!(w.sources.len(), 1);
        let e = w.sources(&st, Some(&listed), after(33));
        assert_eq!((e[0].0, e[0].1), ("gone", "ok"));
        // No list yet: nothing.
        assert!(Watcher::default().sources(&st, None, t0).is_empty());
        // Renamed as said, the list away for a moment: it still is.
        let mut w = Watcher::default();
        w.sources(&st, Some(&listed), t0);
        w.sources(&st, Some(&renamed), after(1));
        assert_eq!(
            names(&w.sources(&st, Some(&renamed), after(12))),
            ["renamed"]
        );
        assert!(w.sources(&st, Some(&[]), after(13)).is_empty());
        assert_eq!(told(&w.problems()).0, ["renamed"]);
    }

    /// A source of sound alone that isn't in the list, its input connected: no problem,
    /// however long. Once it stops, it is lost at once and gone 10 s later; back, though
    /// still not in the list, both are over.
    #[test]
    fn a_connected_source_that_is_not_listed_is_not_gone() {
        let t0 = Instant::now();
        let sends = state(None, 0, true, 0, 0.0);
        let stopped = state(Some("sender closed the connection"), 0, false, 0, 0.0);
        let other = [("X (Y)".to_owned(), "10.0.0.9:5961".to_owned())];
        let mut w = Watcher::default();
        let mut before = sends.clone();
        // One round of the watch, a second after the last: its events, and the problems then.
        let mut round = |st: &Value, second: u64| {
            let mut e = transitions(&before, st);
            e.extend(w.sources(st, Some(&other), t0 + Duration::from_secs(second)));
            before = st.clone();
            let mut p = problems(st);
            p.extend(w.problems());
            let p: Vec<String> = p.iter().map(|x| s(x, "problem").to_owned()).collect();
            (e, p)
        };
        for second in 0..30 {
            let (e, p) = round(&sends, second);
            assert!(e.is_empty() && p.is_empty(), "{e:?} {p:?} at {second} s");
        }
        let (e, p) = round(&stopped, 30);
        assert_eq!((names(&e), p), (vec!["lost"], vec!["lost".to_owned()]));
        for second in 31..40 {
            let (e, p) = round(&stopped, second);
            assert!(e.is_empty() && p == ["lost"], "{e:?} {p:?} at {second} s");
        }
        let (e, p) = round(&stopped, 40);
        assert_eq!(names(&e), ["gone"]);
        assert_eq!(p, ["lost", "gone"]);
        let (e, p) = round(&sends, 41);
        assert_eq!(names(&e), ["recovered", "gone"]);
        assert_eq!((e[1].1, &e[1].3["over"]), ("ok", &json!(true)));
        assert!(p.is_empty(), "{p:?}");
    }

    /// An input that names its source in other capitals than the list has the same source:
    /// it is found by it, and here it is listed, connected or not.
    #[test]
    fn a_source_is_listed_whatever_the_case_of_its_name() {
        let t0 = Instant::now();
        let listed = [("Booth (CAM 1)".to_owned(), "10.0.0.5:5961".to_owned())];
        for connected in [true, false] {
            let st = state(None, 0, connected, 1920, 60.0);
            let mut w = Watcher::default();
            for second in 0..30 {
                let e = w.sources(&st, Some(&listed), t0 + Duration::from_secs(second));
                assert!(e.is_empty(), "{e:?}");
            }
            assert!(w.problems().is_empty());
        }
    }
}
