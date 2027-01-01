//! Addresses and settings: what OSC can reach, what a message does, what a query answers.

use super::*;

/// A setting as an OSC argument: on/off as 0/1 (what most controls take), whole
/// numbers as ints, the rest as floats.
pub(super) fn arg_of(v: &Value) -> Option<Arg> {
    Some(match v {
        Value::Bool(b) => Arg::Int(*b as i32),
        Value::Number(n) if n.is_i64() || n.is_u64() => {
            Arg::Int(n.as_i64().unwrap_or(i64::MAX).min(i32::MAX as i64) as i32)
        }
        Value::Number(n) => Arg::Float(n.as_f64()? as f32),
        Value::String(s) => Arg::Str(s.clone()),
        _ => return None,
    })
}

/// Settings not reachable by OSC: plugin states (large, and set by the plugin) and
/// what the desk keeps for itself.
pub(super) const HIDDEN: &[&str] = &["inserts", "insert_point", "state", "shown"];

/// The desk's places in the settings: an address's first parts, the settings' key, and
/// whether it is numbered.
pub(super) const ROOTS: &[(&str, &str, bool)] = &[
    ("ch", "channels", true),
    ("main", "main", false),
    ("aux", "aux", true),
    ("group", "groups", true),
    ("matrix", "matrix", true),
    ("fx", "fx", true),
    ("headphones", "monitor", false),
    ("dca", "dca", true),
    ("mutegroup", "mute_groups", true),
    ("talkback", "talkback", false),
];

/// Desk-wide settings under `/desk/`.
pub(super) const DESK: &[&str] = &[
    "solo_afl",
    "auto_park",
    "automix",
    "duckers",
    "afv",
    "output_delay",
    "last_stage",
];

/// Every value OSC can reach, by address, as the settings are now.
pub fn flatten(settings: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for &(osc, key, numbered) in ROOTS {
        match (&settings[key], numbered) {
            (Value::Array(items), true) => {
                for (i, v) in items.iter().enumerate() {
                    walk(&format!("/{osc}/{}", i + 1), v, &mut out);
                }
            }
            (v, false) => walk(&format!("/{osc}"), v, &mut out),
            _ => {}
        }
    }
    for k in DESK {
        walk(&format!("/desk/{k}"), &settings[*k], &mut out);
    }
    out
}

pub(super) fn walk(addr: &str, v: &Value, out: &mut Vec<(String, Value)>) {
    match v {
        Value::Object(o) => {
            for (k, v) in o {
                if !HIDDEN.contains(&k.as_str()) {
                    walk(&format!("{addr}/{k}"), v, out);
                }
            }
        }
        Value::Array(a) => {
            for (i, v) in a.iter().enumerate() {
                walk(&format!("{addr}/{}", i + 1), v, out);
            }
        }
        Value::Null => {}
        v => {
            out.push((addr.to_owned(), v.clone()));
            // A level in dB also as the fader's travel.
            if let Some(d) = v.as_f64().filter(|_| is_level(addr)) {
                out.push((format!("{addr}/travel"), json!(db_to_travel(d as f32))));
            }
        }
    }
}

pub(super) fn is_level(addr: &str) -> bool {
    addr.ends_with("/fader") || addr.ends_with("/level")
}

/// What an address changes: the API command, its addressing (`{"n": 3}`), and the
/// path below that (`["eq", "2", "gain"]`).
pub(super) type Target<'a> = (&'static str, Map<String, Value>, Vec<&'a str>);

pub(super) fn target<'a>(parts: &[&'a str]) -> Result<Target<'a>, String> {
    let num = |i: usize| -> Result<u64, String> {
        parts
            .get(i)
            .and_then(|n| n.parse().ok())
            .filter(|&n| n >= 1)
            .ok_or_else(|| format!("/{}: a number from 1 next", parts[0]))
    };
    let mut m = Map::new();
    let (cmd, used) = match parts.first().copied().unwrap_or("") {
        "ch" => {
            m.insert("n".into(), json!(num(1)?));
            ("channel", 2)
        }
        "main" => {
            m.insert("bus".into(), json!("main"));
            ("bus", 1)
        }
        "aux" => {
            m.insert("bus".into(), json!(num(1)?));
            ("bus", 2)
        }
        "headphones" => {
            m.insert("bus".into(), json!("headphones"));
            ("bus", 1)
        }
        "group" => {
            m.insert("group".into(), json!(num(1)?));
            ("group", 2)
        }
        "matrix" => {
            m.insert("matrix".into(), json!(num(1)?));
            ("matrix", 2)
        }
        "fx" => {
            m.insert("fx".into(), json!(num(1)?));
            ("fx", 2)
        }
        "dca" => {
            m.insert("dca".into(), json!(num(1)?));
            ("dca", 2)
        }
        "mutegroup" => {
            m.insert("group".into(), json!(num(1)?));
            ("mute_group", 2)
        }
        "talkback" => ("talkback", 1),
        "desk" if parts.get(1).is_some_and(|k| DESK.contains(k)) => ("desk", 1),
        other => return Err(format!("no OSC address /{other}…")),
    };
    Ok((cmd, m, parts[used..].to_vec()))
}

/// The value a setting takes from an argument, by the setting's type now.
pub(super) fn value_for(now: &Value, arg: &Arg, travel: bool) -> Result<Value, String> {
    // (Not NaN or infinite: JSON has no such number, it became null, and the merge then
    // dropped the setting — a fader back at unity.)
    let num = || {
        match arg {
            Arg::Int(i) => Some(*i as f64),
            Arg::Float(f) => Some(*f as f64),
            Arg::Bool(b) => Some(*b as u8 as f64),
            Arg::Str(s) => s.trim().parse().ok(),
            Arg::Nil => None,
        }
        .filter(|x: &f64| x.is_finite())
    };
    Ok(match now {
        Value::Bool(_) => Value::Bool(match arg {
            Arg::Bool(b) => *b,
            Arg::Int(i) => *i != 0,
            Arg::Float(f) => *f >= 0.5,
            Arg::Str(s) => idn_common::text::parse_on_off(s) == Some(true),
            Arg::Nil => return Err("on/off: 1 or 0".into()),
        }),
        Value::Number(n) => {
            let x = num().ok_or("a number")?;
            if travel {
                json!(travel_to_db(x.clamp(0.0, 1.0) as f32))
            } else if n.is_f64() {
                json!(x)
            } else {
                json!(x.round().max(0.0) as u64)
            }
        }
        Value::String(_) => match arg {
            Arg::Str(s) => json!(s),
            Arg::Nil => return Err("a string".into()),
            _ => json!(num().unwrap_or(0.0).to_string()),
        },
        // Unset (an optional setting): as the argument comes.
        Value::Null => match arg {
            Arg::Bool(b) => json!(b),
            Arg::Int(i) => json!(i),
            Arg::Float(f) => json!(f),
            Arg::Str(s) => json!(s),
            Arg::Nil => return Err("a value".into()),
        },
        _ => return Err("this address holds several settings: address one of them".into()),
    })
}

/// A merge patch setting `path` (from 1 in arrays; nulls keep the others) to `v`.
pub(super) fn nest(path: &[&str], v: Value) -> Value {
    path.iter().rev().fold(v, |v, p| match p.parse::<usize>() {
        Ok(i) if i >= 1 => {
            let mut a = vec![Value::Null; i];
            a[i - 1] = v;
            Value::Array(a)
        }
        _ => json!({ *p: v }),
    })
}

/// The API commands `/cmd` runs: an operator's at a console (levels, mutes, sends,
/// scenes recalled and saved, recording, solo, talkback, the soundcheck's transport). Not settings
/// of the desk or the machine, restarts, the lock, saving or deleting, endpoints, plugins
/// or network routes.
pub const OSC_COMMANDS: &[&str] = &[
    "channel",
    "channels",
    "bus",
    "group",
    "matrix",
    "fx",
    "dca",
    "send",
    "mute_group",
    "talkback",
    "button",
    "press",
    "clear_solo",
    "loudness_reset",
    "snapshot_recall",
    // Saving a scene too (the one save OSC may do: a controller's "store" button).
    "snapshot_save",
    "preset_load",
    "preamp",
    "record_start",
    "record_stop",
    "record_marker",
    "soundcheck_transport",
    "soundcheck_loop",
    "soundcheck_live",
];

/// Whether `v` holds a plugin insert's key anywhere.
pub(super) fn carries_inserts(v: &Value) -> bool {
    match v {
        Value::Object(o) => o
            .iter()
            .any(|(k, v)| k == "inserts" || k == "insert_point" || carries_inserts(v)),
        Value::Array(a) => a.iter().any(carries_inserts),
        _ => false,
    }
}

/// What a message does to the desk: the command and its body. `Ok(None)`: a query.
pub fn command_for(msg: &Message, settings: &Value) -> Result<Option<(String, Value)>, String> {
    let parts: Vec<&str> = msg
        .addr
        .split('/')
        .skip(1)
        .filter(|p| !p.is_empty())
        .collect();
    let first = msg.args.first();
    let text = || match first {
        Some(Arg::Str(s)) => Ok(s.clone()),
        _ => Err(format!("{}: a name", msg.addr)),
    };
    // Actions.
    match parts.as_slice() {
        ["snapshot", "recall"] => {
            return Ok(Some(("snapshot_recall".into(), json!({"name": text()?}))));
        }
        ["snapshot", "save"] => {
            return Ok(Some(("snapshot_save".into(), json!({"name": text()?}))));
        }
        ["button", n, "press"] => {
            // A button's release (0) does nothing.
            if matches!(first, Some(Arg::Int(0)) | Some(Arg::Bool(false)))
                || matches!(first, Some(Arg::Float(f)) if *f < 0.5)
            {
                return Ok(Some(("".into(), Value::Null)));
            }
            let n: u64 = n.parse().map_err(|_| "/button/N/press")?;
            return Ok(Some(("press".into(), json!({"button": n}))));
        }
        // An X32 preamp behind a channel (§M.23.1): gain (dB), phantom, invert (the X32
        // polarity); not a desk setting, so the `preamp` command.
        ["ch", n, "preamp", what @ ("gain" | "phantom" | "invert")] if first.is_some() => {
            let n: u64 = n
                .parse()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or("/ch/N/preamp: a channel from 1")?;
            let arg = first.unwrap_or(&Arg::Nil);
            let body = if *what == "gain" {
                json!({"n": n, "gain_db": value_for(&json!(0.0), arg, false)?})
            } else {
                json!({"n": n, *what: value_for(&json!(false), arg, false)?})
            };
            return Ok(Some(("preamp".into(), body)));
        }
        ["clear_solo"] => return Ok(Some(("clear_solo".into(), json!({})))),
        ["loudness_reset"] => return Ok(Some(("loudness_reset".into(), json!({})))),
        // (Neither waits for the disk: one that doesn't answer held up every message after it
        // for 20 s. How it went are the events `recorder_failed` and `record_finished`.)
        ["record", "start"] => {
            return Ok(Some(("record_start".into(), json!({"wait": false}))));
        }
        ["record", "stop"] => {
            return Ok(Some(("record_stop".into(), json!({"wait": false}))));
        }
        // A marker in the recording being made (§M.13), named by a text argument; a
        // button's release (0) does nothing.
        ["record", "marker"] => {
            if matches!(first, Some(Arg::Int(0)) | Some(Arg::Bool(false)))
                || matches!(first, Some(Arg::Float(f)) if *f < 0.5)
            {
                return Ok(Some(("".into(), Value::Null)));
            }
            let body = match first {
                Some(Arg::Str(name)) => json!({ "name": name }),
                _ => json!({}),
            };
            return Ok(Some(("record_marker".into(), body)));
        }
        // An operator's API command ([`OSC_COMMANDS`]), its body as JSON text.
        ["cmd"] => {
            let cmd = text()?;
            // OSC has no password and any sender on the network may reach it: only what
            // an operator at a console sends; the rest from the desk's panel or API
            // (it was every command but two).
            if !OSC_COMMANDS.contains(&cmd.as_str()) {
                return Err(format!("/cmd {cmd}: from the desk's panel only"));
            }
            let body = match msg.args.get(1) {
                Some(Arg::Str(b)) => {
                    serde_json::from_str(b).map_err(|e| format!("/cmd: bad JSON: {e}"))?
                }
                _ => json!({}),
            };
            // A strip's patch may carry its plugin inserts: from the panel only (§M.16;
            // `/cmd bus {"inserts": …}` loaded any plugin).
            if carries_inserts(&body) {
                return Err(format!(
                    "/cmd {cmd}: plugin inserts from the desk's panel only"
                ));
            }
            return Ok(Some((cmd, body)));
        }
        _ => {}
    }
    if first.is_none() {
        return Ok(None);
    }
    let (cmd, mut addressing, mut path) = target(&parts)?;
    let travel = path.last() == Some(&"travel");
    if travel {
        path.pop();
    }
    if path.is_empty() || HIDDEN.iter().any(|h| path.contains(h)) {
        return Err(format!("{}: not a setting", msg.addr));
    }
    if travel && !is_level(&format!("/{}", path.join("/"))) {
        return Err(format!("{}: travel is for faders and levels", msg.addr));
    }
    // The setting now, for its type (unset, an optional one, is null).
    let mut pointer = String::new();
    match ROOTS.iter().find(|r| r.0 == parts[0]) {
        Some(&(_, key, true)) => {
            pointer = format!("/{key}/{}", parts[1].parse::<usize>().unwrap_or(1) - 1)
        }
        Some(&(_, key, false)) => pointer = format!("/{key}"),
        None => {}
    }
    for p in &path {
        match p.parse::<usize>() {
            Ok(i) if i >= 1 => pointer += &format!("/{}", i - 1),
            _ => pointer += &format!("/{p}"),
        }
    }
    let now = settings
        .pointer(&pointer)
        .ok_or_else(|| format!("{}: no such setting", msg.addr))?;
    let v = value_for(now, first.unwrap_or(&Arg::Nil), travel)?;
    let patch = nest(&path, v);
    if let Value::Object(p) = patch {
        addressing.extend(p);
    }
    Ok(Some((cmd.into(), Value::Object(addressing))))
}

/// The replies to a query: every value under the address.
pub fn query(addr: &str, settings: &Value) -> Vec<Message> {
    query_flat(addr, &flatten(settings))
}

/// [`query`] over settings flattened before ([`flatten`]).
pub(super) fn query_flat(addr: &str, flat: &[(String, Value)]) -> Vec<Message> {
    let addr = addr.trim_end_matches('/');
    let under = |a: &str| {
        a.strip_prefix(addr)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    flat.iter()
        .filter(|(a, _)| under(a))
        .filter_map(|(a, v)| Some(Message::new(a.clone(), vec![arg_of(v)?])))
        .collect()
}
