//! Reading operations as commands give them: places in samples or seconds, lanes, names,
//! colours, fades ([`Op::parse`], [`Op::parse_all`]).

use super::{Lanes, Op, RippleMode, SNAP_MS, SNAP_MS_MAX, Snap, StretchTo, To, Values};
use crate::record::edit::{Curve, Fade, GAIN_MAX, GAIN_MIN, Lane, NAME_MAX};
use crate::record::markers;
use idn_common::text::unknown_key;
use serde_json::Value;

fn samples(s: f64, rate: u32) -> Option<i64> {
    let v = (s * f64::from(rate)).round();
    (v.is_finite() && v.abs() < 9.0e15).then_some(v as i64)
}

/// A place or a length in `v`: `key` in samples, or `key_s` in seconds.
fn place(v: &Value, key: &str, rate: u32) -> Result<Option<u64>, String> {
    if let Some(x) = v.get(key).filter(|x| !x.is_null()) {
        return x
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("{key}: a whole number of samples"));
    }
    match v.get(format!("{key}_s")).filter(|x| !x.is_null()) {
        None => Ok(None),
        Some(x) => x
            .as_f64()
            .and_then(|s| samples(s, rate))
            .and_then(|n| u64::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("{key}_s: seconds, not below 0")),
    }
}

fn need(v: &Value, key: &str, rate: u32) -> Result<u64, String> {
    place(v, key, rate)?.ok_or_else(|| format!("{key} (or {key}_s) is needed"))
}

/// A signed distance in `v`: `key` in samples, or `key_s` in seconds.
fn offset(v: &Value, key: &str, rate: u32) -> Result<Option<i64>, String> {
    if let Some(x) = v.get(key).filter(|x| !x.is_null()) {
        return x
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("{key}: a whole number of samples"));
    }
    match v.get(format!("{key}_s")).filter(|x| !x.is_null()) {
        None => Ok(None),
        Some(x) => x
            .as_f64()
            .and_then(|s| samples(s, rate))
            .map(Some)
            .ok_or_else(|| format!("{key}_s: seconds")),
    }
}

fn id_of(v: &Value, key: &str) -> Result<String, String> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 24)
        .map(str::to_owned)
        .ok_or_else(|| format!("{key}: an id is needed"))
}

fn lanes_of(v: &Value) -> Result<Lanes, String> {
    match &v["lanes"] {
        Value::String(s) if s == "all" => Ok(Lanes::All),
        Value::Array(a) if !a.is_empty() => a
            .iter()
            .map(|x| x.as_u64().and_then(|n| u32::try_from(n).ok()))
            .collect::<Option<Vec<u32>>>()
            .map(Lanes::Tracks)
            .ok_or_else(|| "lanes: \"all\" or a list of track numbers".to_owned()),
        _ => Err("lanes: \"all\" or a list of track numbers".to_owned()),
    }
}

fn ripple_of(v: &Value) -> Result<RippleMode, String> {
    match &v["ripple"] {
        Value::Null | Value::Bool(false) => Ok(RippleMode::Off),
        Value::Bool(true) => Ok(RippleMode::Lanes),
        Value::String(s) if s == "all" => Ok(RippleMode::All),
        _ => Err("ripple: true, false or \"all\"".to_owned()),
    }
}

fn snap_of(v: &Value, rate: u32) -> Result<Option<Snap>, String> {
    match &v["snap"] {
        Value::Null => return Ok(None),
        Value::String(s) if s == "zero" => {}
        _ => return Err("snap: \"zero\"".to_owned()),
    }
    let ms = match &v["snap_ms"] {
        Value::Null => SNAP_MS as f64,
        x => x
            .as_f64()
            .filter(|m| *m > 0.0 && *m <= SNAP_MS_MAX as f64)
            .ok_or_else(|| format!("snap_ms: above 0, to {SNAP_MS_MAX}"))?,
    };
    let lane = match &v["snap_lane"] {
        Value::Null => None,
        x => Some(
            x.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| "snap_lane: a track number".to_owned())?,
        ),
    };
    Ok(Some(Snap {
        within: ((ms * f64::from(rate) / 1000.0).round() as u64).max(1),
        lane,
    }))
}

/// A region's name: trimmed; refused when too long or with control characters.
fn name_of(v: &str) -> Result<String, String> {
    markers::text("name", v, NAME_MAX).map(Option::unwrap_or_default)
}

/// A marker's name, as [`name_of`]: as long as a recording's marker takes.
fn marker_name_of(v: &str) -> Result<String, String> {
    markers::text("name", v, markers::NAME_MAX).map(Option::unwrap_or_default)
}

/// A colour: `#RGB` or `#RRGGBB`.
fn colour_ok(c: &str) -> bool {
    c.strip_prefix('#')
        .is_some_and(|h| (h.len() == 3 || h.len() == 6) && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A text a command may give, leave out, or clear with null (or an empty one).
fn text_of(
    v: &Value,
    key: &str,
    read: impl Fn(&str) -> Result<String, String>,
) -> Result<Option<Option<String>>, String> {
    match v.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) => {
            let t = read(s)?;
            Ok(Some((!t.is_empty()).then_some(t)))
        }
        Some(_) => Err(format!("{key}: text or null")),
    }
}

/// The colour in `v` under `key`: a region's `colour`, a marker's `color`.
fn colour_of(v: &Value, key: &str) -> Result<Option<Option<String>>, String> {
    text_of(v, key, |c| {
        if c.is_empty() || colour_ok(c) {
            Ok(c.to_owned())
        } else {
            Err(format!("{key}: #RGB or #RRGGBB"))
        }
    })
}

fn curve_of(v: &Value) -> Result<Curve, String> {
    match &v["curve"] {
        Value::Null => Ok(Curve::default()),
        Value::String(s) => Curve::parse(s).ok_or_else(|| "curve: linear, power or s".to_owned()),
        _ => Err("curve: linear, power or s".to_owned()),
    }
}

fn fade_of(v: &Value, key: &str, rate: u32) -> Result<Option<Option<Fade>>, String> {
    match v.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(f) if f.is_object() => {
            let len = need(f, "len", rate).map_err(|e| format!("{key}: {e}"))?;
            let curve = curve_of(f)?;
            Ok(Some((len > 0).then_some(Fade { len, curve })))
        }
        Some(_) => Err(format!("{key}: {{len, curve}} or null")),
    }
}

/// An op's names, and those of its places and lengths, which may have `_s` after them
/// (seconds).
type Names = (&'static [&'static str], &'static [&'static str]);

/// [`Names`] of the op `what`; `None`: no such op.
fn names_of(what: &str) -> Option<Names> {
    let names: Names = match what {
        "split" => (&["lanes", "snap", "snap_ms", "snap_lane"], &["at"]),
        "trim" => (
            &["region", "ripple", "snap", "snap_ms", "snap_lane"],
            &["start", "end"],
        ),
        "slip" => (&["region"], &["by"]),
        "stretch" => (&["region", "speed", "ripple"], &["length", "end"]),
        "move" => (&["region", "ripple"], &["at", "by"]),
        "delete" => (&["region", "lanes", "ripple"], &["from", "to"]),
        "duplicate" => (&["region", "ripple"], &["at"]),
        "insert" => (&["lane", "ripple"], &["in", "out", "at"]),
        "set" => (
            &[
                "region", "gain_db", "mute", "name", "colour", "fade_in", "fade_out",
            ],
            &[],
        ),
        "crossfade" => (&["left", "right", "curve"], &["len"]),
        "marker_add" => (&["name", "color"], &["at"]),
        "marker_set" => (&["marker", "name", "color"], &["at"]),
        "marker_delete" => (&["marker"], &[]),
        "region_marker_add" => (&["region", "name"], &["at"]),
        "region_marker_set" => (&["region", "marker", "name"], &["at"]),
        "region_marker_delete" => (&["region", "marker"], &[]),
        _ => return None,
    };
    Some(names)
}

/// The first name in the op `v` that means nothing there, with its place in it
/// (`fade_in.curv`). It was passed over, and the op did something else than asked.
fn misnamed(v: &Value) -> Option<String> {
    let (plain, places) = names_of(v["op"].as_str()?)?;
    let known = |k: &str| {
        let place = k.strip_suffix("_s").unwrap_or(k);
        k == "op" || plain.contains(&k) || places.contains(&place)
    };
    let mut given = v.as_object()?.iter().filter(|(_, x)| !x.is_null());
    let unknown = given.find(|(k, _)| !known(k)).map(|(k, _)| k.clone());
    unknown.or_else(|| {
        ["fade_in", "fade_out"].into_iter().find_map(|f| {
            let k = unknown_key(&v[f], &["len", "len_s", "curve"])?;
            Some(format!("{f}.{k}"))
        })
    })
}

impl Op {
    /// An op as a command gives it (`{"op": "split", …}`), places in samples or, with
    /// `_s` after the name, in seconds at `rate`.
    pub fn parse(v: &Value, rate: u32) -> Result<Op, String> {
        let what = v["op"].as_str().ok_or("op: its name is needed")?;
        let op = match what {
            "split" => Op::Split {
                at: need(v, "at", rate)?,
                lanes: lanes_of(v)?,
                snap: snap_of(v, rate)?,
            },
            "trim" => {
                let (start, end) = (place(v, "start", rate)?, place(v, "end", rate)?);
                if start.is_none() && end.is_none() {
                    return Err("trim: start or end is needed".to_owned());
                }
                Op::Trim {
                    region: id_of(v, "region")?,
                    start,
                    end,
                    ripple: ripple_of(v)?,
                    snap: snap_of(v, rate)?,
                }
            }
            "slip" => Op::Slip {
                region: id_of(v, "region")?,
                by: offset(v, "by", rate)?.ok_or("slip: by (or by_s) is needed")?,
            },
            "stretch" => {
                let to = if let Some(s) = v.get("speed").filter(|x| !x.is_null()) {
                    StretchTo::Speed(s.as_f64().ok_or("speed: a number")?)
                } else if let Some(l) = place(v, "length", rate)? {
                    StretchTo::Length(l)
                } else if let Some(e) = place(v, "end", rate)? {
                    StretchTo::End(e)
                } else {
                    return Err("stretch: speed, length or end is needed".to_owned());
                };
                Op::Stretch {
                    region: id_of(v, "region")?,
                    to,
                    ripple: ripple_of(v)?,
                }
            }
            "move" => {
                let to = match (place(v, "at", rate)?, offset(v, "by", rate)?) {
                    (Some(at), None) => To::At(at),
                    (None, Some(by)) => To::By(by),
                    _ => return Err("move: at or by is needed, one of them".to_owned()),
                };
                Op::Move {
                    region: id_of(v, "region")?,
                    to,
                    ripple: ripple_of(v)?,
                }
            }
            "delete" if v.get("region").is_some() => Op::Delete {
                region: id_of(v, "region")?,
                ripple: ripple_of(v)?,
            },
            "delete" => Op::DeleteRange {
                from: need(v, "from", rate)?,
                to: need(v, "to", rate)?,
                lanes: lanes_of(v)?,
                ripple: ripple_of(v)?,
            },
            "duplicate" => Op::Duplicate {
                region: id_of(v, "region")?,
                at: need(v, "at", rate)?,
                ripple: ripple_of(v)?,
            },
            "insert" => Op::Insert {
                lane: Lane::parse(&v["lane"]).ok_or("lane: \"all\" or a track number")?,
                start: need(v, "in", rate)?,
                out: need(v, "out", rate)?,
                at: need(v, "at", rate)?,
                ripple: ripple_of(v)?,
            },
            "set" => {
                let gain_db = match v.get("gain_db") {
                    None | Some(Value::Null) => None,
                    Some(x) => Some(
                        x.as_f64()
                            .filter(|g| (GAIN_MIN..=GAIN_MAX).contains(g))
                            .ok_or_else(|| format!("gain_db: {GAIN_MIN} to {GAIN_MAX}"))?,
                    ),
                };
                let mute = match v.get("mute") {
                    None | Some(Value::Null) => None,
                    Some(x) => Some(x.as_bool().ok_or("mute: true or false")?),
                };
                Op::Set {
                    region: id_of(v, "region")?,
                    values: Values {
                        gain_db,
                        mute,
                        name: text_of(v, "name", name_of)?,
                        colour: colour_of(v, "colour")?,
                        fade_in: fade_of(v, "fade_in", rate)?,
                        fade_out: fade_of(v, "fade_out", rate)?,
                    },
                }
            }
            "crossfade" => Op::Crossfade {
                left: id_of(v, "left")?,
                right: id_of(v, "right")?,
                len: need(v, "len", rate)?,
                curve: curve_of(v)?,
            },
            "marker_add" => Op::MarkerAdd {
                at: need(v, "at", rate)?,
                name: marker_name_of(v["name"].as_str().unwrap_or(""))?,
                color: colour_of(v, "color")?.flatten(),
            },
            "marker_set" => Op::MarkerSet {
                marker: id_of(v, "marker")?,
                at: place(v, "at", rate)?,
                name: v
                    .get("name")
                    .and_then(Value::as_str)
                    .map(marker_name_of)
                    .transpose()?,
                color: colour_of(v, "color")?,
            },
            "marker_delete" => Op::MarkerDelete {
                marker: id_of(v, "marker")?,
            },
            "region_marker_add" => Op::RegionMarkerAdd {
                region: id_of(v, "region")?,
                at: need(v, "at", rate)?,
                name: marker_name_of(v["name"].as_str().unwrap_or(""))?,
            },
            "region_marker_set" => Op::RegionMarkerSet {
                region: id_of(v, "region")?,
                marker: id_of(v, "marker")?,
                at: place(v, "at", rate)?,
                name: v
                    .get("name")
                    .and_then(Value::as_str)
                    .map(marker_name_of)
                    .transpose()?,
            },
            "region_marker_delete" => Op::RegionMarkerDelete {
                region: id_of(v, "region")?,
                marker: id_of(v, "marker")?,
            },
            other => return Err(format!("no such op: {other}")),
        };
        Ok(op)
    }

    /// A command's `ops`.
    pub fn parse_all(v: &Value, rate: u32) -> Result<Vec<Op>, String> {
        let a = v
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or("ops: a list of ops is needed")?;
        if a.len() > 1000 {
            return Err("ops: at most 1000 in one step".to_owned());
        }
        a.iter()
            .enumerate()
            .map(|(i, o)| {
                if let Some(name) = misnamed(o) {
                    return Err(format!(
                        "no such field {:?}",
                        format!("ops.{}.{name}", i + 1)
                    ));
                }
                Op::parse(o, rate).map_err(|e| format!("op {}: {e}", i + 1))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_misspelt_name_is_refused_with_its_place() {
        let mark = json!({"op": "marker_add", "at_s": 1.5, "name": null});
        for (op, why) in [
            (json!({"op": "trim", "regoin": "r1", "end": 5}), "regoin"),
            (json!({"op": "split", "at_ms": 5, "lanes": "all"}), "at_ms"),
            (
                json!({"op": "slip", "region": "r1", "by": 1, "region_s": 1}),
                "region_s",
            ),
            (
                json!({"op": "set", "region": "r1", "fade_in": {"len_s": 1, "curv": "s"}}),
                "fade_in.curv",
            ),
        ] {
            let e = Op::parse_all(&json!([mark, op]), 48_000).unwrap_err();
            assert_eq!(e, format!("no such field \"ops.2.{why}\""));
        }
        assert_eq!(Op::parse_all(&json!([mark]), 48_000).unwrap().len(), 1);
        // (An op there isn't is named itself.)
        let e = Op::parse_all(&json!([{"op": "wobble", "x": 1}]), 48_000).unwrap_err();
        assert_eq!(e, "op 1: no such op: wobble");
    }
}
