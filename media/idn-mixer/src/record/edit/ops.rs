//! An edit list's operations (§M.37), and the overlap rule: two regions of a lane
//! overlap only as a crossfade; a region placed or moved over another trims what is
//! underneath (one covered whole is removed, one covered in the middle is split round
//! it). A crossfade an operation cuts into is dissolved: the earlier region then stops
//! where the later one starts.
//!
//! [`apply`] does a step's ops on a list in order; the caller works on a copy, so a
//! refusal leaves nothing done.

use super::{
    Curve, EditList, FADE_MAX_SECS, Fade, GAIN_MAX, GAIN_MIN, Ground, Lane, MARKERS_MAX, Marker,
    NAME_MAX, REGIONS_MAX, Region, RegionMarker, STRETCH_MIN_MS,
};
use crate::record::markers;
use crate::stretch::{SPEED_MAX, SPEED_MIN};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

/// Zero crossings are looked for this far from the place asked (milliseconds), when the
/// op doesn't say, and at most.
pub const SNAP_MS: u64 = 5;
pub const SNAP_MS_MAX: u64 = 50;

/// Why a step was not done.
#[derive(Debug, Clone, PartialEq)]
pub enum Refused {
    /// The list's `rev` is another than the caller's: this one.
    Stale(u64),
    /// More than a list holds: the limit's name.
    Limit(&'static str),
    Other(String),
}

impl Refused {
    /// As a command answers it.
    pub fn json(&self) -> Value {
        match self {
            Refused::Stale(rev) => json!({"error": "stale", "rev": rev}),
            Refused::Limit(what) => {
                json!({"error": format!("limit: {what}"), "limit": what})
            }
            Refused::Other(e) => json!({"error": e}),
        }
    }

    pub(super) fn io(e: std::io::Error) -> Refused {
        Refused::Other(format!("the list could not be written: {e}"))
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Stale(rev) => write!(f, "stale (the list's rev is {rev})"),
            Refused::Limit(what) => write!(f, "limit: {what}"),
            Refused::Other(e) => f.write_str(e),
        }
    }
}

type R<T> = Result<T, Refused>;

fn no<T>(why: impl Into<String>) -> R<T> {
    Err(Refused::Other(why.into()))
}

/// The lanes an op is done on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lanes {
    /// Every track's lane and the cut lane.
    All,
    Tracks(Vec<u32>),
}

/// What an op does to what lies later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RippleMode {
    /// Nothing else moves.
    #[default]
    Off,
    /// Everything later on the op's own lanes moves.
    Lanes,
    /// Everything later on every lane moves, the timeline's markers too.
    All,
}

/// A place moved to the nearest zero crossing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snap {
    /// How far to look (samples).
    pub within: u64,
    /// The track whose crossing every lane takes (none: each lane its own).
    pub lane: Option<u32>,
}

/// Where a region is moved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum To {
    At(u64),
    By(i64),
}

/// What a stretch is set by.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StretchTo {
    Speed(f64),
    /// A length on the timeline.
    Length(u64),
    /// An end place on the timeline.
    End(u64),
}

/// A region's own values as `set` gives them: `None` leaves one as it is; an inner
/// `None` clears it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Values {
    pub gain_db: Option<f64>,
    pub mute: Option<bool>,
    pub name: Option<Option<String>>,
    pub colour: Option<Option<String>>,
    pub fade_in: Option<Option<Fade>>,
    pub fade_out: Option<Option<Fade>>,
}

/// One operation.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Split {
        at: u64,
        lanes: Lanes,
        snap: Option<Snap>,
    },
    Trim {
        region: String,
        start: Option<u64>,
        end: Option<u64>,
        ripple: RippleMode,
        snap: Option<Snap>,
    },
    Slip {
        region: String,
        by: i64,
    },
    Stretch {
        region: String,
        to: StretchTo,
        ripple: RippleMode,
    },
    Move {
        region: String,
        to: To,
        ripple: RippleMode,
    },
    Delete {
        region: String,
        ripple: RippleMode,
    },
    DeleteRange {
        from: u64,
        to: u64,
        lanes: Lanes,
        ripple: RippleMode,
    },
    Duplicate {
        region: String,
        at: u64,
        ripple: RippleMode,
    },
    Insert {
        lane: Lane,
        start: u64,
        out: u64,
        at: u64,
        ripple: RippleMode,
    },
    Set {
        region: String,
        values: Values,
    },
    Crossfade {
        left: String,
        right: String,
        len: u64,
        curve: Curve,
    },
    MarkerAdd {
        at: u64,
        name: String,
        color: Option<String>,
    },
    MarkerSet {
        marker: String,
        at: Option<u64>,
        name: Option<String>,
        color: Option<Option<String>>,
    },
    MarkerDelete {
        marker: String,
    },
    RegionMarkerAdd {
        region: String,
        at: u64,
        name: String,
    },
    RegionMarkerSet {
        region: String,
        marker: String,
        at: Option<u64>,
        name: Option<String>,
    },
    RegionMarkerDelete {
        region: String,
        marker: String,
    },
}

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
            .map(|(i, o)| Op::parse(o, rate).map_err(|e| format!("op {}: {e}", i + 1)))
            .collect()
    }
}

/// A place as a clock reads it: `h:mm:ss`.
fn clock(at: u64, rate: u32) -> String {
    let s = at / u64::from(rate.max(1));
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn lanes_words(l: &Lanes) -> String {
    match l {
        Lanes::All => "all tracks".to_owned(),
        Lanes::Tracks(t) if t.len() == 1 => format!("track {}", t[0]),
        Lanes::Tracks(t) => format!("{} tracks", t.len()),
    }
}

/// A step's description when the client gives none, from its ops.
pub fn describe(ops: &[Op], rate: u32) -> String {
    let Some(first) = ops.first() else {
        return "Nothing".to_owned();
    };
    let mut d = match first {
        Op::Split { at, lanes, .. } => {
            format!("Split at {} on {}", clock(*at, rate), lanes_words(lanes))
        }
        Op::Trim { .. } => "Trim a region".to_owned(),
        Op::Slip { .. } => "Slip a region".to_owned(),
        Op::Stretch { .. } => "Stretch a region".to_owned(),
        Op::Move { to: To::At(at), .. } => format!("Move a region to {}", clock(*at, rate)),
        Op::Move { .. } => "Move a region".to_owned(),
        Op::Delete { .. } => "Delete a region".to_owned(),
        Op::DeleteRange {
            from, to, lanes, ..
        } => format!(
            "Delete {} to {} on {}",
            clock(*from, rate),
            clock(*to, rate),
            lanes_words(lanes)
        ),
        Op::Duplicate { at, .. } => format!("Duplicate a region to {}", clock(*at, rate)),
        Op::Insert { at, .. } => format!("Insert a region at {}", clock(*at, rate)),
        Op::Set { .. } => "Change a region".to_owned(),
        Op::Crossfade { .. } => "Crossfade".to_owned(),
        Op::MarkerAdd { at, .. } => format!("Add a marker at {}", clock(*at, rate)),
        Op::MarkerSet { .. } => "Change a marker".to_owned(),
        Op::MarkerDelete { .. } => "Delete a marker".to_owned(),
        Op::RegionMarkerAdd { .. } => "Add a marker in a region".to_owned(),
        Op::RegionMarkerSet { .. } => "Change a marker in a region".to_owned(),
        Op::RegionMarkerDelete { .. } => "Delete a marker in a region".to_owned(),
    };
    if ops.len() > 1 {
        d.push_str(&format!(" and {} more", ops.len() - 1));
    }
    d
}

/// Later sound moved along the timeline: on `lanes`, everything from `from` on, by `by`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Ripple {
    pub lanes: Vec<Lane>,
    pub from: u64,
    pub by: i64,
}

impl Ripple {
    /// What moves it all back.
    pub fn back(&self) -> Ripple {
        Ripple {
            lanes: self.lanes.clone(),
            from: self.from.saturating_add_signed(self.by),
            by: -self.by,
        }
    }

    /// These turned back: each moved back, the last first.
    pub fn all_back(ripples: &[Ripple]) -> Vec<Ripple> {
        ripples.iter().rev().map(Ripple::back).collect()
    }
}

/// What a step's ops say beside the list's change.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Outcome {
    /// The places used, where an op chose them (a snap): by lane, or `start`/`end`;
    /// `alone: true` after a stretch of one track by itself.
    pub places: Map<String, Value>,
    pub ripples: Vec<Ripple>,
}

/// A region's start moved to timeline sample `t`, its sound staying where it is: more
/// of the recording uncovered, or less of it used.
fn start_to(r: &mut Region, t: u64, n: u64) -> R<()> {
    if t >= r.end(n) {
        return no("that would leave a region under 1 sample");
    }
    if t >= r.at {
        let d = t - r.at;
        let sd = r.source_of(d, n).min(r.source_len(n).saturating_sub(1));
        if r.stretched() {
            r.len = r.len.map(|l| l - d);
        }
        r.start += sd;
    } else {
        let d = r.at - t;
        let sd = r.source_of(d, n);
        if sd > r.start {
            return no(format!(
                "no more of the recording before that on {}",
                r.lane.words()
            ));
        }
        if r.stretched() {
            r.len = r.len.map(|l| l + d);
        }
        r.start -= sd;
    }
    r.at = t;
    fades_fit(r, n);
    Ok(())
}

/// A region's end moved to timeline sample `t`.
fn end_to(r: &mut Region, t: u64, n: u64) -> R<()> {
    let end = r.end(n);
    if t <= r.at {
        return no("that would leave a region under 1 sample");
    }
    if t <= end {
        let d = end - t;
        let sd = r.source_of(d, n).min(r.source_len(n).saturating_sub(1));
        let out = r.out_now(n) - sd;
        if r.stretched() {
            r.len = r.len.map(|l| l - d);
        }
        r.out = Some(out);
    } else {
        let d = t - end;
        let sd = r.source_of(d, n);
        let out = r.out_now(n).saturating_add(sd);
        if r.out.is_none() || out > n {
            return no(format!(
                "no more of the recording after that on {}",
                r.lane.words()
            ));
        }
        if r.stretched() {
            r.len = r.len.map(|l| l + d);
        }
        r.out = Some(out);
    }
    fades_fit(r, n);
    Ok(())
}

/// A region's fades kept inside it.
fn fades_fit(r: &mut Region, n: u64) {
    let len = r.len_now(n);
    for f in [&mut r.fade_in, &mut r.fade_out] {
        if let Some(x) = f {
            x.len = x.len.min(len);
            if x.len == 0 {
                *f = None;
            }
        }
    }
}

/// The sample of a region's lane at timeline sample `t`, on from its start or back
/// before it (`None`: before the recording's first).
fn source_at(r: &Region, t: u64, n: u64) -> Option<u64> {
    if t >= r.at {
        Some(r.start + r.source_of(t - r.at, n))
    } else {
        r.start.checked_sub(r.source_of(r.at - t, n))
    }
}

/// Whether two regions of a lane (holding `n` samples) overlap as a crossfade: the
/// earlier one's fade-out and the later one's fade-in over exactly the overlap.
pub fn crossfaded(a: &Region, b: &Region, n: u64) -> bool {
    let (e, l) = if a.at <= b.at { (a, b) } else { (b, a) };
    let (e_end, l_end) = (e.end(n), l.end(n));
    e.at < l.at
        && e_end > l.at
        && e_end <= l_end
        && e.fade_out.is_some_and(|f| f.len == e_end - l.at)
        && l.fade_in.is_some_and(|f| f.len == e_end - l.at)
}

struct Work<'a> {
    l: &'a mut EditList,
    g: &'a dyn Ground,
    out: Outcome,
}

impl Work<'_> {
    fn n(&self, lane: Lane) -> u64 {
        self.g.len(lane).unwrap_or(0)
    }

    fn idx(&self, id: &str) -> R<usize> {
        match self.l.regions.iter().position(|r| r.id == id) {
            Some(i) => Ok(i),
            None => no(format!("no region {id}")),
        }
    }

    fn span(&self, id: &str) -> R<(u64, u64)> {
        let r = &self.l.regions[self.idx(id)?];
        Ok((r.at, r.end(self.n(r.lane))))
    }

    /// Every lane: the cut lane, the recording's tracks, and any other a region is on.
    fn every(&self) -> Vec<Lane> {
        let mut v = vec![Lane::All];
        v.extend(self.g.tracks().into_iter().map(Lane::Track));
        for r in &self.l.regions {
            if !v.contains(&r.lane) {
                v.push(r.lane);
            }
        }
        v
    }

    fn lanes(&self, lanes: &Lanes) -> R<Vec<Lane>> {
        match lanes {
            Lanes::All => Ok(self.every()),
            Lanes::Tracks(t) => t
                .iter()
                .map(|n| match self.g.len(Lane::Track(*n)) {
                    Some(_) => Ok(Lane::Track(*n)),
                    None => no(format!("no track {n} in the recording")),
                })
                .collect(),
        }
    }

    /// The lanes a ripple moves: none, the op's own, or every one.
    fn rippled(&self, mode: RippleMode, own: &[Lane]) -> Option<Vec<Lane>> {
        match mode {
            RippleMode::Off => None,
            RippleMode::Lanes => Some(own.to_vec()),
            RippleMode::All => Some(self.every()),
        }
    }

    fn set_start(&mut self, id: &str, t: u64) -> R<()> {
        let i = self.idx(id)?;
        let n = self.n(self.l.regions[i].lane);
        start_to(&mut self.l.regions[i], t, n)
    }

    fn set_end(&mut self, id: &str, t: u64) -> R<()> {
        let i = self.idx(id)?;
        let n = self.n(self.l.regions[i].lane);
        end_to(&mut self.l.regions[i], t, n)
    }

    fn remove(&mut self, id: &str) {
        self.l.regions.retain(|r| r.id != id);
    }

    fn add(&mut self, r: Region) -> R<()> {
        if self.l.regions.len() >= REGIONS_MAX {
            return Err(Refused::Limit("regions"));
        }
        self.l.regions.push(r);
        Ok(())
    }

    /// The region cut at timeline sample `t` inside it: the earlier piece keeps the id,
    /// the later one's new id is answered.
    fn split(&mut self, id: &str, t: u64) -> R<String> {
        let i = self.idx(id)?;
        let n = self.n(self.l.regions[i].lane);
        let mut right = self.l.regions[i].clone();
        let end = right.end(n);
        if t <= right.at || t >= end || right.source_len(n) < 2 {
            return no("that would leave a region under 1 sample");
        }
        let d = t - right.at;
        let cut = right.start + right.source_of(d, n).clamp(1, right.source_len(n) - 1);
        let stretched = right.stretched();
        let total = right.len_now(n);
        right.id = self.l.id('r');
        let left = &mut self.l.regions[i];
        left.out = Some(cut);
        left.fade_out = None;
        left.markers.retain(|m| m.at < cut);
        right.start = cut;
        right.at = t;
        right.fade_in = None;
        right.markers.retain(|m| m.at >= cut);
        if stretched {
            left.len = Some(d);
            right.len = Some(total - d);
        }
        fades_fit(left, n);
        fades_fit(&mut right, n);
        let new = right.id.clone();
        self.add(right)?;
        Ok(new)
    }

    /// A lane's regions that lie across timeline sample `t` cut there.
    fn split_lane(&mut self, lane: Lane, t: u64, except: &HashSet<String>) -> R<()> {
        let n = self.n(lane);
        let under: Vec<String> = self
            .l
            .regions
            .iter()
            .filter(|r| r.lane == lane && r.at < t && t < r.end(n) && !except.contains(&r.id))
            .map(|r| r.id.clone())
            .collect();
        for id in under {
            self.split(&id, t)?;
        }
        Ok(())
    }

    fn crossfaded(&self, a: &Region, b: &Region) -> bool {
        crossfaded(a, b, self.n(a.lane))
    }

    /// The span `a..b` of a lane made empty of every region but those in `keep`: what
    /// is underneath is trimmed, removed when covered whole, split round it when
    /// covered in the middle. A region still in a crossfade with `partner` is left.
    fn clear(
        &mut self,
        lane: Lane,
        a: u64,
        b: u64,
        keep: &HashSet<String>,
        partner: Option<&str>,
    ) -> R<()> {
        if a >= b {
            return Ok(());
        }
        let n = self.n(lane);
        let partner = partner.and_then(|p| self.l.region(p).cloned());
        let under: Vec<String> = self
            .l
            .regions
            .iter()
            .filter(|r| r.lane == lane && r.at < b && a < r.end(n) && !keep.contains(&r.id))
            .map(|r| r.id.clone())
            .collect();
        for id in under {
            let r = &self.l.regions[self.idx(&id)?];
            let (s, e) = (r.at, r.end(n));
            if partner.as_ref().is_some_and(|p| self.crossfaded(p, r)) {
                continue;
            }
            if s >= a && e <= b {
                self.remove(&id);
            } else if s < a && e > b {
                self.split(&id, b)?;
                self.set_end(&id, a)?;
            } else if s < a {
                self.set_end(&id, a)?;
            } else {
                self.set_start(&id, b)?;
            }
        }
        Ok(())
    }

    /// What lies under a region placed or moved trimmed away (its crossfades that still
    /// hold are kept).
    fn settle(&mut self, id: &str) -> R<()> {
        let (a, b) = self.span(id)?;
        let lane = self.l.regions[self.idx(id)?].lane;
        let keep = HashSet::from([id.to_owned()]);
        self.clear(lane, a, b, &keep, Some(id))
    }

    /// Everything from `from` on moved by `by` on `lanes`; with the cut lane, the
    /// timeline's markers too.
    fn shift(&mut self, lanes: &[Lane], from: u64, by: i64, except: &HashSet<String>) -> R<()> {
        if by == 0 {
            return Ok(());
        }
        for r in &mut self.l.regions {
            if lanes.contains(&r.lane) && r.at >= from && !except.contains(&r.id) {
                r.at = match r.at.checked_add_signed(by) {
                    Some(at) => at,
                    None => return no("that would move a region before the timeline's start"),
                };
            }
        }
        if lanes.contains(&Lane::All) {
            for m in &mut self.l.markers {
                if m.at >= from {
                    m.at = m.at.saturating_add_signed(by);
                }
            }
        }
        self.out.ripples.push(Ripple {
            lanes: lanes.to_vec(),
            from,
            by,
        });
        Ok(())
    }

    /// A gap of `len` opened at `p` on `lanes`: what lies across `p` is cut there, and
    /// everything from `p` on moves later.
    fn open_gap(&mut self, lanes: &[Lane], p: u64, len: u64, except: &HashSet<String>) -> R<()> {
        for lane in lanes {
            self.split_lane(*lane, p, except)?;
        }
        let by = i64::try_from(len).map_err(|_| Refused::Other("too far".into()))?;
        self.shift(lanes, p, by, except)
    }

    /// The span `a..b` closed on `lanes`: what is in it is cut away, and everything
    /// after it moves earlier.
    fn close_gap(&mut self, lanes: &[Lane], a: u64, b: u64, except: &HashSet<String>) -> R<()> {
        if a >= b {
            return Ok(());
        }
        for lane in lanes {
            self.clear(*lane, a, b, except, None)?;
        }
        if lanes.contains(&Lane::All) {
            for m in &mut self.l.markers {
                if m.at >= a && m.at < b {
                    m.at = b;
                }
            }
        }
        let by = i64::try_from(b - a).map_err(|_| Refused::Other("too far".into()))?;
        self.shift(lanes, b, -by, except)
    }

    /// Overlaps that are no crossfade taken away: the earlier region stops where the
    /// later one starts.
    fn heal(&mut self) -> R<()> {
        let lanes: HashSet<Lane> = self.l.regions.iter().map(|r| r.lane).collect();
        let mut gone: HashSet<usize> = HashSet::new();
        for lane in lanes {
            let n = self.n(lane);
            // (The lane's regions by their place in the list, in the timeline's order: a
            // trimmed end changes neither.)
            let mut ix: Vec<usize> = (0..self.l.regions.len())
                .filter(|i| self.l.regions[*i].lane == lane)
                .collect();
            ix.sort_by_key(|i| self.l.regions[*i].at);
            let mut w = 0;
            while w + 1 < ix.len() {
                let (a, b) = (&self.l.regions[ix[w]], &self.l.regions[ix[w + 1]]);
                let (a_end, b_at) = (a.end(n), b.at);
                let third = ix.get(w + 2).is_some_and(|c| a_end > self.l.regions[*c].at);
                if a_end <= b_at || (crossfaded(a, b, n) && !third) {
                    w += 1;
                } else if b_at > a.at {
                    end_to(&mut self.l.regions[ix[w]], b_at, n)?;
                    w += 1;
                } else {
                    gone.insert(ix.remove(w));
                    w = w.saturating_sub(1);
                }
            }
        }
        if !gone.is_empty() {
            let mut i = 0;
            self.l.regions.retain(|_| {
                i += 1;
                !gone.contains(&(i - 1))
            });
        }
        Ok(())
    }

    /// The place `t` on a track's lane moved to the nearest zero crossing of its sound.
    fn snapped(&self, track: u32, t: u64, snap: Snap) -> u64 {
        let lane = Lane::Track(track);
        let n = self.n(lane);
        let Some((r, src)) = self.l.under(lane, t, self.g).into_iter().next() else {
            return t;
        };
        self.snapped_in(r, src, snap, n).unwrap_or(t)
    }

    /// The timeline place of the zero crossing nearest sample `src` of a region's lane.
    fn snapped_in(&self, r: &Region, src: u64, snap: Snap, n: u64) -> Option<u64> {
        let Lane::Track(track) = r.lane else {
            return None;
        };
        let z = self.g.zero(track, src, snap.within)?;
        if z >= r.start {
            Some(r.at + r.timeline_of(z - r.start, n))
        } else {
            r.at.checked_sub(r.timeline_of(r.start - z, n))
        }
    }

    /// The regions that lie whole inside `a..b`, on every lane.
    fn inside(&self, a: u64, b: u64) -> HashSet<String> {
        self.l
            .regions
            .iter()
            .filter(|r| r.at >= a && r.end(self.n(r.lane)) <= b)
            .map(|r| r.id.clone())
            .collect()
    }

    /// Every lane cut at the edges of `a..b`: what lies inside then goes as one.
    fn cut_out(&mut self, a: u64, b: u64) -> R<HashSet<String>> {
        let none = HashSet::new();
        for lane in self.every() {
            self.split_lane(lane, a, &none)?;
            self.split_lane(lane, b, &none)?;
        }
        Ok(self.inside(a, b))
    }

    fn split_op(&mut self, at: u64, lanes: &Lanes, snap: Option<Snap>) -> R<()> {
        let lanes = self.lanes(lanes)?;
        let all = snap.and_then(|s| s.lane.map(|l| self.snapped(l, at, s)));
        for lane in lanes {
            let t = match (snap, all, lane) {
                (None, ..) => at,
                (_, Some(t), _) => t,
                (Some(s), None, Lane::Track(n)) => self.snapped(n, at, s),
                (Some(_), None, Lane::All) => {
                    return no("snap on the cut lane needs snap_lane");
                }
            };
            self.out.places.insert(lane.key(), json!(t));
            self.split_lane(lane, t, &HashSet::new())?;
        }
        Ok(())
    }

    fn trim(
        &mut self,
        id: &str,
        start: Option<u64>,
        end: Option<u64>,
        ripple: RippleMode,
        snap: Option<Snap>,
    ) -> R<()> {
        let r = self.l.regions[self.idx(id)?].clone();
        if r.lane == Lane::All {
            if snap.is_some_and(|s| s.lane.is_none()) {
                return no("snap on the cut lane needs snap_lane");
            }
            return self.trim_cut(id, start, end, ripple, snap);
        }
        let n = self.n(r.lane);
        let snapped = |w: &Work, t: u64| -> u64 {
            let Some(s) = snap else { return t };
            let own = source_at(&r, t, n).and_then(|src| w.snapped_in(&r, src, s, n));
            match s.lane {
                Some(l) => w.snapped(l, t, s),
                None => own.unwrap_or(t),
            }
        };
        let own = [r.lane];
        let lanes = self.rippled(ripple, &own);
        let me = HashSet::from([id.to_owned()]);
        let none = HashSet::new();
        if lanes.is_some() {
            // (A ripple takes the region's crossfades away first.)
            let (a, b) = self.span(id)?;
            self.clear(r.lane, a, b, &me, None)?;
        }
        if let Some(t) = start {
            let t = snapped(self, t);
            self.out.places.insert("start".into(), json!(t));
            let (a, _) = self.span(id)?;
            match &lanes {
                None => self.set_start(id, t)?,
                Some(l) if t >= a => {
                    self.set_start(id, t)?;
                    self.close_gap(l, a, t, &none)?;
                }
                Some(l) => {
                    self.open_gap(l, a, a - t, &none)?;
                    self.set_start(id, a)?;
                }
            }
        }
        if let Some(t) = end {
            let t = snapped(self, t);
            self.out.places.insert("end".into(), json!(t));
            let (_, b) = self.span(id)?;
            match &lanes {
                None => self.set_end(id, t)?,
                Some(l) if t <= b => {
                    self.set_end(id, t)?;
                    self.close_gap(l, t, b, &me)?;
                }
                Some(l) => {
                    self.open_gap(l, b, t - b, &me)?;
                    self.set_end(id, t)?;
                }
            }
        }
        if lanes.is_none() {
            self.settle(id)?;
        }
        Ok(())
    }

    /// A trim of a cut-lane region: its span on every lane. A start or an end moved
    /// inward cuts that part away on every lane; moved outward, the regions whose edge
    /// lies on the span's edge uncover more of their recording with it.
    fn trim_cut(
        &mut self,
        id: &str,
        start: Option<u64>,
        end: Option<u64>,
        ripple: RippleMode,
        snap: Option<Snap>,
    ) -> R<()> {
        let every = self.every();
        let rippled = ripple != RippleMode::Off;
        let none = HashSet::new();
        let place = |w: &Work, t: u64| match snap {
            Some(s) => s.lane.map_or(t, |l| w.snapped(l, t, s)),
            None => t,
        };
        if let Some(t) = start {
            let t = place(self, t);
            self.out.places.insert("start".into(), json!(t));
            let (a, b) = self.span(id)?;
            if t >= b {
                return no("that would leave a region under 1 sample");
            }
            if t >= a {
                if rippled {
                    self.close_gap(&every, a, t, &none)?;
                } else {
                    for lane in &every {
                        self.clear(*lane, a, t, &none, None)?;
                    }
                }
            } else {
                let edge: HashSet<String> = self
                    .l
                    .regions
                    .iter()
                    .filter(|r| r.at == a && r.end(self.n(r.lane)) <= b)
                    .map(|r| r.id.clone())
                    .collect();
                if rippled {
                    self.open_gap(&every, a, a - t, &none)?;
                    for e in &edge {
                        self.set_start(e, a)?;
                    }
                } else {
                    for e in &edge {
                        self.set_start(e, t)?;
                    }
                    for lane in &every {
                        self.clear(*lane, t, a, &edge, None)?;
                    }
                }
            }
        }
        if let Some(t) = end {
            let t = place(self, t);
            self.out.places.insert("end".into(), json!(t));
            let (a, b) = self.span(id)?;
            if t <= a {
                return no("that would leave a region under 1 sample");
            }
            if t <= b {
                if rippled {
                    self.close_gap(&every, t, b, &none)?;
                } else {
                    for lane in &every {
                        self.clear(*lane, t, b, &none, None)?;
                    }
                }
            } else {
                let edge: HashSet<String> = self
                    .l
                    .regions
                    .iter()
                    .filter(|r| r.at >= a && r.end(self.n(r.lane)) == b)
                    .map(|r| r.id.clone())
                    .collect();
                if rippled {
                    self.open_gap(&every, b, t - b, &edge)?;
                }
                for e in &edge {
                    self.set_end(e, t)?;
                }
                if !rippled {
                    for lane in &every {
                        self.clear(*lane, b, t, &edge, None)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn slip(&mut self, id: &str, by: i64) -> R<()> {
        let i = self.idx(id)?;
        let n = self.n(self.l.regions[i].lane);
        let r = &mut self.l.regions[i];
        if r.lane == Lane::All {
            return no("the cut lane's regions do not slip");
        }
        let Some(out) = r.out else {
            return no("a region at the growing end of a recording does not slip: split it first");
        };
        match (r.start.checked_add_signed(by), out.checked_add_signed(by)) {
            (Some(s), Some(o)) if o <= n => {
                r.start = s;
                r.out = Some(o);
                Ok(())
            }
            _ => no(format!(
                "no more of the recording there on {}",
                r.lane.words()
            )),
        }
    }

    fn stretch(&mut self, id: &str, to: StretchTo, ripple: RippleMode) -> R<()> {
        let r = self.l.regions[self.idx(id)?].clone();
        if r.lane == Lane::All {
            return self.stretch_cut(id, to, ripple);
        }
        let n = self.n(r.lane);
        if r.out.is_none() {
            return no(
                "a region at the growing end of a recording does not stretch: split it first",
            );
        }
        let src = r.source_len(n);
        let len = match to {
            StretchTo::Speed(v) if (SPEED_MIN..=SPEED_MAX).contains(&v) => {
                (src as f64 / v).round() as u64
            }
            StretchTo::Speed(_) => 0,
            StretchTo::Length(l) => l,
            StretchTo::End(e) => e.saturating_sub(r.at),
        };
        let ratio = if len == 0 {
            0.0
        } else {
            src as f64 / len as f64
        };
        if !(SPEED_MIN - 1e-9..=SPEED_MAX + 1e-9).contains(&ratio) {
            return no(format!("speed: {SPEED_MIN} to {SPEED_MAX}"));
        }
        let (speed, new) = if len == src {
            (None, None)
        } else {
            let v = match to {
                StretchTo::Speed(v) => v,
                _ => ratio,
            };
            (Some(v), Some(len))
        };
        let (a, b) = (r.at, r.end(n));
        let t = a + len;
        let me = HashSet::from([id.to_owned()]);
        let lanes = self.rippled(ripple, &[r.lane]);
        if let Some(l) = &lanes {
            self.clear(r.lane, a, b, &me, None)?;
            if t > b {
                self.open_gap(l, b, t - b, &me)?;
            }
        }
        let i = self.idx(id)?;
        let x = &mut self.l.regions[i];
        x.speed = speed;
        x.len = new;
        fades_fit(x, n);
        match &lanes {
            Some(l) => self.close_gap(l, t, b, &me)?,
            None => self.settle(id)?,
        }
        self.out.places.insert("alone".into(), json!(true));
        self.out.places.insert("end".into(), json!(t));
        Ok(())
    }

    /// A stretch of a cut-lane region: its span on every lane together. The lanes are
    /// cut at its edges, and every region inside is placed and sized through the one
    /// speed (a gap in it too), so the tracks stay in time with each other.
    fn stretch_cut(&mut self, id: &str, to: StretchTo, ripple: RippleMode) -> R<()> {
        let (a, b) = self.span(id)?;
        let old = b - a;
        let len = match to {
            StretchTo::Speed(v) if (SPEED_MIN..=SPEED_MAX).contains(&v) => {
                (old as f64 / v).round() as u64
            }
            StretchTo::Speed(_) => 0,
            StretchTo::Length(l) => l,
            StretchTo::End(e) => e.saturating_sub(a),
        };
        let by = if len == 0 {
            0.0
        } else {
            old as f64 / len as f64
        };
        if !(SPEED_MIN - 1e-9..=SPEED_MAX + 1e-9).contains(&by) {
            return no(format!("speed: {SPEED_MIN} to {SPEED_MAX}"));
        }
        let group = self.cut_out(a, b)?;
        let every = self.every();
        let rippled = ripple != RippleMode::Off;
        if rippled && len > old {
            self.open_gap(&every, b, len - old, &group)?;
        }
        let scale = |x: u64| -> u64 {
            u64::try_from((u128::from(x) * u128::from(len) + u128::from(old / 2)) / u128::from(old))
                .unwrap_or(u64::MAX)
        };
        for i in 0..self.l.regions.len() {
            if !group.contains(&self.l.regions[i].id) {
                continue;
            }
            let n = self.n(self.l.regions[i].lane);
            let r = &mut self.l.regions[i];
            if r.out.is_none() {
                return no(
                    "a region at the growing end of a recording does not stretch: split it first",
                );
            }
            let (s, e) = (a + scale(r.at - a), a + scale(r.end(n) - a));
            let src = r.source_len(n);
            if e <= s {
                return no("that would leave a region under 1 sample");
            }
            r.at = s;
            if e - s == src {
                (r.speed, r.len) = (None, None);
            } else {
                (r.speed, r.len) = (Some(src as f64 / (e - s) as f64), Some(e - s));
            }
            fades_fit(r, n);
        }
        for m in &mut self.l.markers {
            if m.at >= a && m.at < b {
                m.at = a + scale(m.at - a);
            }
        }
        if rippled {
            self.close_gap(&every, a + len, b, &group)?;
        } else {
            for lane in &every {
                self.clear(*lane, b, a + len, &group, None)?;
            }
        }
        self.out.places.insert("end".into(), json!(a + len));
        Ok(())
    }

    fn target(a: u64, to: To) -> R<u64> {
        match to {
            To::At(t) => Ok(t),
            To::By(d) => match a.checked_add_signed(d) {
                Some(t) => Ok(t),
                None => no("that would move a region before the timeline's start"),
            },
        }
    }

    fn move_op(&mut self, id: &str, to: To, ripple: RippleMode) -> R<()> {
        let lane = self.l.regions[self.idx(id)?].lane;
        let (a, b) = self.span(id)?;
        let t = Work::target(a, to)?;
        let (group, own) = if lane == Lane::All {
            (self.cut_out(a, b)?, self.every())
        } else {
            (HashSet::from([id.to_owned()]), vec![lane])
        };
        match self.rippled(ripple, &own) {
            Some(l) => {
                if lane != Lane::All {
                    self.clear(lane, a, b, &group, None)?;
                }
                self.close_gap(&l, a, b, &group)?;
                self.open_gap(&l, t, b - a, &group)?;
            }
            None if lane == Lane::All => {
                for x in &own {
                    self.clear(*x, t, t + (b - a), &group, None)?;
                }
            }
            None => {}
        }
        for r in &mut self.l.regions {
            if group.contains(&r.id) {
                r.at = r.at - a + t;
            }
        }
        if lane != Lane::All && ripple == RippleMode::Off {
            self.settle(id)?;
        }
        Ok(())
    }

    fn delete(&mut self, id: &str, ripple: RippleMode) -> R<()> {
        let lane = self.l.regions[self.idx(id)?].lane;
        let (a, b) = self.span(id)?;
        let none = HashSet::new();
        if lane == Lane::All {
            let every = self.every();
            return if ripple == RippleMode::Off {
                every
                    .iter()
                    .try_for_each(|l| self.clear(*l, a, b, &none, None))
            } else {
                self.close_gap(&every, a, b, &none)
            };
        }
        self.remove(id);
        match self.rippled(ripple, &[lane]) {
            Some(l) => self.close_gap(&l, a, b, &none),
            None => Ok(()),
        }
    }

    fn delete_range(&mut self, from: u64, to: u64, lanes: &Lanes, ripple: RippleMode) -> R<()> {
        if from >= to {
            return no("delete: from must be before to");
        }
        let lanes = self.lanes(lanes)?;
        let none = HashSet::new();
        match self.rippled(ripple, &lanes) {
            Some(l) => self.close_gap(&l, from, to, &none),
            None => lanes
                .iter()
                .try_for_each(|l| self.clear(*l, from, to, &none, None)),
        }
    }

    /// A copy of a region with ids of its own, closed at what is recorded now.
    fn copy_of(&mut self, r: &Region) -> Region {
        let mut c = r.clone();
        c.out = Some(r.out_now(self.n(r.lane)));
        c.id = self.l.id('r');
        for m in &mut c.markers {
            m.id = self.l.id('k');
        }
        c
    }

    fn duplicate(&mut self, id: &str, at: u64, ripple: RippleMode) -> R<()> {
        let r = self.l.regions[self.idx(id)?].clone();
        let (a, b) = self.span(id)?;
        let none = HashSet::new();
        // (The copies: the region, or for the cut lane's what its span holds on every
        // lane, cut at the span's edges.)
        let mut copies = Vec::new();
        if r.lane == Lane::All {
            let within: Vec<Region> = self
                .l
                .regions
                .iter()
                .filter(|x| x.at < b && a < x.end(self.n(x.lane)))
                .cloned()
                .collect();
            for x in within {
                let n = self.n(x.lane);
                let mut c = self.copy_of(&x);
                if c.at < a {
                    start_to(&mut c, a, n)?;
                }
                if c.end(n) > b {
                    end_to(&mut c, b, n)?;
                }
                c.at = c.at - a + at;
                copies.push(c);
            }
        } else {
            let mut c = self.copy_of(&r);
            c.at = at;
            copies.push(c);
        }
        let own = if r.lane == Lane::All {
            self.every()
        } else {
            vec![r.lane]
        };
        match self.rippled(ripple, &own) {
            Some(l) => self.open_gap(&l, at, b - a, &none)?,
            None => {
                for lane in &own {
                    self.clear(*lane, at, at + (b - a), &none, None)?;
                }
            }
        }
        let marks: usize = copies.iter().map(|c| c.markers.len()).sum();
        if self.marker_count() + marks > MARKERS_MAX {
            return Err(Refused::Limit("markers"));
        }
        copies.into_iter().try_for_each(|c| self.add(c))
    }

    fn insert(&mut self, lane: Lane, start: u64, out: u64, at: u64, ripple: RippleMode) -> R<()> {
        if start >= out {
            return no("insert: in must be before out");
        }
        let own = if lane == Lane::All {
            self.every()
        } else {
            vec![lane]
        };
        for l in &own {
            match self.g.len(*l) {
                Some(n) if out <= n => {}
                Some(_) => return no(format!("no more of the recording there on {}", l.words())),
                None => return no(format!("no {} in the recording", l.words())),
            }
        }
        let none = HashSet::new();
        match self.rippled(ripple, &own) {
            Some(l) => self.open_gap(&l, at, out - start, &none)?,
            None => {
                for l in &own {
                    self.clear(*l, at, at + (out - start), &none, None)?;
                }
            }
        }
        for l in own {
            let id = self.l.id('r');
            self.add(Region::plain(id, l, start, Some(out), at))?;
        }
        Ok(())
    }

    fn set(&mut self, id: &str, v: &Values) -> R<()> {
        let i = self.idx(id)?;
        let n = self.n(self.l.regions[i].lane);
        let rate = u64::from(self.l.rate);
        let r = &mut self.l.regions[i];
        let sound =
            v.gain_db.is_some() || v.mute.is_some() || v.fade_in.is_some() || v.fade_out.is_some();
        if r.lane == Lane::All && sound {
            return no("the cut lane's regions take a name and a colour only");
        }
        let len = r.len_now(n);
        for f in [v.fade_in, v.fade_out].into_iter().flatten().flatten() {
            if f.len > len || f.len > FADE_MAX_SECS * rate {
                return no(format!("a fade: inside its region, to {FADE_MAX_SECS} s"));
            }
        }
        if let Some(g) = v.gain_db {
            r.gain_db = g;
        }
        if let Some(m) = v.mute {
            r.mute = m;
        }
        if let Some(x) = &v.name {
            r.name.clone_from(x);
        }
        if let Some(x) = &v.colour {
            r.colour.clone_from(x);
        }
        if let Some(f) = v.fade_in {
            r.fade_in = f;
        }
        if let Some(f) = v.fade_out {
            r.fade_out = f;
        }
        Ok(())
    }

    fn crossfade(&mut self, left: &str, right: &str, len: u64, curve: Curve) -> R<()> {
        let (l, r) = (
            self.l.regions[self.idx(left)?].clone(),
            self.l.regions[self.idx(right)?].clone(),
        );
        if l.lane != r.lane || l.lane == Lane::All || l.id == r.id {
            return no("crossfade: two regions of one track");
        }
        if len == 0 {
            return no("crossfade: len above 0");
        }
        let n = self.n(l.lane);
        let (l_end, r_at) = (l.end(n), r.at);
        if l.at >= r.at || l_end < r_at {
            return no("crossfade: the two regions must touch, left before right");
        }
        // (One there already is taken back to its join first.)
        let join = r_at + (l_end - r_at) / 2;
        let before = len / 2;
        let Some(new_start) = join.checked_sub(before) else {
            return no("crossfade: no room before the join");
        };
        let uncover = |e: Refused| match e {
            Refused::Other(e) => Refused::Other(format!("crossfade: {e}")),
            e => e,
        };
        self.set_end(left, join + (len - before)).map_err(uncover)?;
        self.set_start(right, new_start).map_err(uncover)?;
        let fade = Some(Fade { len, curve });
        let i = self.idx(left)?;
        self.l.regions[i].fade_out = fade;
        let i = self.idx(right)?;
        self.l.regions[i].fade_in = fade;
        let (a, b) = (
            &self.l.regions[self.idx(left)?],
            &self.l.regions[self.idx(right)?],
        );
        if !self.crossfaded(a, b) {
            return no("crossfade: longer than one of the regions");
        }
        Ok(())
    }

    fn marker_count(&self) -> usize {
        self.l.markers.len()
            + self
                .l
                .regions
                .iter()
                .map(|r| r.markers.len())
                .sum::<usize>()
    }

    fn marker(&mut self, id: &str) -> R<&mut Marker> {
        match self.l.markers.iter_mut().find(|m| m.id == id) {
            Some(m) => Ok(m),
            None => no(format!("no marker {id}")),
        }
    }

    fn one(&mut self, op: &Op) -> R<()> {
        match op {
            Op::Split { at, lanes, snap } => self.split_op(*at, lanes, *snap),
            Op::Trim {
                region,
                start,
                end,
                ripple,
                snap,
            } => self.trim(region, *start, *end, *ripple, *snap),
            Op::Slip { region, by } => self.slip(region, *by),
            Op::Stretch { region, to, ripple } => self.stretch(region, *to, *ripple),
            Op::Move { region, to, ripple } => self.move_op(region, *to, *ripple),
            Op::Delete { region, ripple } => self.delete(region, *ripple),
            Op::DeleteRange {
                from,
                to,
                lanes,
                ripple,
            } => self.delete_range(*from, *to, lanes, *ripple),
            Op::Duplicate { region, at, ripple } => self.duplicate(region, *at, *ripple),
            Op::Insert {
                lane,
                start,
                out,
                at,
                ripple,
            } => self.insert(*lane, *start, *out, *at, *ripple),
            Op::Set { region, values } => self.set(region, values),
            Op::Crossfade {
                left,
                right,
                len,
                curve,
            } => self.crossfade(left, right, *len, *curve),
            Op::MarkerAdd { at, name, color } => {
                if self.marker_count() >= MARKERS_MAX {
                    return Err(Refused::Limit("markers"));
                }
                let id = self.l.id('m');
                self.out.places.insert("marker".into(), json!(id));
                self.l.markers.push(Marker {
                    id,
                    at: *at,
                    name: name.clone(),
                    color: color.clone(),
                });
                Ok(())
            }
            Op::MarkerSet {
                marker,
                at,
                name,
                color,
            } => {
                let m = self.marker(marker)?;
                if let Some(at) = at {
                    m.at = *at;
                }
                if let Some(n) = name {
                    m.name.clone_from(n);
                }
                if let Some(c) = color {
                    m.color.clone_from(c);
                }
                Ok(())
            }
            Op::MarkerDelete { marker } => {
                self.marker(marker)?;
                self.l.markers.retain(|m| m.id != *marker);
                Ok(())
            }
            Op::RegionMarkerAdd { region, at, name } => {
                if self.marker_count() >= MARKERS_MAX {
                    return Err(Refused::Limit("markers"));
                }
                let i = self.idx(region)?;
                let id = self.l.id('k');
                self.out.places.insert("marker".into(), json!(id));
                self.l.regions[i].markers.push(RegionMarker {
                    id,
                    at: *at,
                    name: name.clone(),
                });
                Ok(())
            }
            Op::RegionMarkerSet {
                region,
                marker,
                at,
                name,
            } => {
                let i = self.idx(region)?;
                let Some(m) = self.l.regions[i]
                    .markers
                    .iter_mut()
                    .find(|m| m.id == *marker)
                else {
                    return no(format!("no marker {marker} in region {region}"));
                };
                if let Some(at) = at {
                    m.at = *at;
                }
                if let Some(n) = name {
                    m.name.clone_from(n);
                }
                Ok(())
            }
            Op::RegionMarkerDelete { region, marker } => {
                let i = self.idx(region)?;
                let had = self.l.regions[i].markers.len();
                self.l.regions[i].markers.retain(|m| m.id != *marker);
                if self.l.regions[i].markers.len() == had {
                    return no(format!("no marker {marker} in region {region}"));
                }
                Ok(())
            }
        }
    }
}

/// Whether a list keeps the rules: its limits, each region inside its lane's
/// recording, and no overlap but a crossfade.
pub fn check(l: &EditList, g: &dyn Ground) -> R<()> {
    if l.regions.len() > REGIONS_MAX {
        return Err(Refused::Limit("regions"));
    }
    let marks = l.markers.len() + l.regions.iter().map(|r| r.markers.len()).sum::<usize>();
    if marks > MARKERS_MAX {
        return Err(Refused::Limit("markers"));
    }
    let stretch_min = u64::from(l.rate) * STRETCH_MIN_MS / 1000;
    for r in &l.regions {
        let Some(n) = g.len(r.lane) else {
            return no(format!("no {} in the recording", r.lane.words()));
        };
        let Some(out) = r.out else {
            if g.growing() {
                continue;
            }
            return no(format!(
                "region {}: open-ended in a finished recording",
                r.id
            ));
        };
        if r.start >= out || out > n {
            return no(format!(
                "that lies outside what is recorded on {}",
                r.lane.words()
            ));
        }
        let len = r.len_now(n);
        if len == 0 {
            return no("that would leave a region under 1 sample");
        }
        if r.stretched() {
            let ratio = r.ratio(n);
            if len < stretch_min {
                return no(format!(
                    "a stretched region must stay {STRETCH_MIN_MS} ms long at least"
                ));
            }
            if !(SPEED_MIN * 0.98..=SPEED_MAX * 1.02).contains(&ratio) {
                return no(format!("speed: {SPEED_MIN} to {SPEED_MAX}"));
            }
        }
        if [r.fade_in, r.fade_out]
            .iter()
            .flatten()
            .any(|f| f.len > len)
        {
            return no(format!("region {}: a fade longer than the region", r.id));
        }
    }
    let lanes: HashSet<Lane> = l.regions.iter().map(|r| r.lane).collect();
    for lane in lanes {
        let n = g.len(lane).unwrap_or(0);
        let on = l.lane(lane);
        for (i, a) in on.iter().enumerate() {
            let Some(b) = on.get(i + 1) else { break };
            let a_end = a.end(n);
            if a_end <= b.at {
                continue;
            }
            let third = on.get(i + 2).is_some_and(|c| a_end > c.at);
            if !crossfaded(a, b, n) || third {
                return no(format!(
                    "that would put a region over another on {}",
                    lane.words()
                ));
            }
        }
    }
    Ok(())
}

/// A step's `ops` done on `list`, in order. An `Err` leaves `list` part-changed: the
/// caller works on a copy.
pub fn apply(list: &mut EditList, ops: &[Op], g: &dyn Ground) -> R<Outcome> {
    let mut w = Work {
        l: list,
        g,
        out: Outcome::default(),
    };
    for op in ops {
        w.one(op)?;
        w.heal()?;
    }
    let out = w.out;
    check(list, g)?;
    Ok(out)
}
