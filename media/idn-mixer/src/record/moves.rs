//! Mix moves (§M.35): every change of the desk's settings while a recording is made, kept
//! beside it in `moves.jsonl`, one JSON object a line, so a mix can be played back with
//! the recording, in exports too.
//!
//! The first line is `{"at": 0, "rate": R, "base": "desk.json"}`: the settings at the
//! start are the recording's `desk.json` (§M.34). Each other line is `{"at": N, "set":
//! PATCH}`: at sample N from the recording's start, a JSON merge patch of the settings
//! with only what changed; an array's elements are keyed by their index as text, from 0
//! (`{"channels": {"3": {"fader": -6.0}}}`). Plugins' saved states are not in it (a
//! `"plugin_state": true` where one changed), nor the settings kept with the desk
//! ([`NOT_MIX`]), nor solo and listen. A leaf is written at most once in
//! [`COALESCE_MS`]. Lines are appended and synced about once a second: a crash loses the
//! last second at most, and a torn last line is skipped when the file is read.

use crate::desk::{Insert, PluginState, Settings};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};

/// The moves' file in a recording's folder.
pub const FILE: &str = "moves.jsonl";
/// The file as it was before its last rewrite.
pub const BACKUP: &str = "moves.jsonl.bak";
/// What the moves change: the desk's settings as the recording started.
pub const BASE: &str = super::DESK;
/// A leaf of the settings is written at most once in this long (ms).
pub const COALESCE_MS: u64 = 10;
/// Moves in one answer, at most.
pub const ANSWER_MAX: usize = 5000;
/// Where a plugin's saved state changed (the state itself is not a move).
pub const PLUGIN_STATE: &str = "plugin_state";
/// The settings that are not part of a mix: kept with the desk, the IEM mixes, the
/// headphones and how solo is heard.
pub const NOT_MIX: [&str; 39] = [
    "x32",
    "last_stage",
    "net_wait",
    "net_wait_ms",
    "net_safety_pct",
    "mdns_fallback",
    "net_kept_days",
    "endpoints",
    "block",
    "rate",
    "record_format",
    "recordings_place",
    "edit_history_max",
    "edit_cut_fade_ms",
    "osc_client_keep_s",
    "behind_ms",
    "level_ramp_ms",
    "clock_held_max",
    "clock_restarted_keep_s",
    "sound_missing_clear_s",
    "record_gap_max_s",
    "record_buffer_s",
    "record_buffer_mb",
    "record_late_s",
    "record_late_clear_s",
    "plugins_run_without_failed",
    "plugins_sleep",
    "plugins_sleep_after_s",
    "plugins_over_share",
    "player_patch",
    "auto_park",
    "iem_control",
    "iem_meter_hz",
    "iem_frame_ms",
    "iem_mixes",
    "includes_iem",
    "feedback",
    "monitor",
    "solo_afl",
];
/// A strip's keys for listening and for the desk's layout (a channel placed by itself
/// once its input has sound), not mixing.
const LISTENING: [&str; 3] = ["solo", "listen", "shown"];
/// The settings kept whole for a quick locate: every this many moves at first, and this
/// many of them at most (then every second one goes, and they are twice as far apart).
const CHECKPOINT_MOVES: usize = 256;
const CHECKPOINTS_MAX: usize = 32;
/// `moves.jsonl` read, at most (bytes).
const FILE_MAX: u64 = 512 << 20;
/// A plugin's state changed, while two settings are compared.
const CHANGED: &str = "\u{1}";

/// A place in the settings: its keys from the top, an array's elements by their index.
pub type Keys = Vec<String>;

/// One move: at a sample from the recording's start, a merge patch of the settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Move {
    pub at: u64,
    pub set: Value,
}

impl Move {
    fn line(&self) -> String {
        json!({"at": self.at, "set": self.set}).to_string()
    }
}

/// The file's first line.
fn header(rate: u32, base: &str) -> String {
    json!({"at": 0, "rate": rate, "base": base}).to_string()
}

/// A move as `moves_set` gives it: its place, in samples or in seconds, and its patch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MoveChange {
    /// Samples from the recording's start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    /// Seconds from the recording's start (in place of `at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_s: Option<f64>,
    /// A JSON merge patch of the desk's settings (an array's elements keyed by their
    /// index as text, from 0). A mix version's change may have none, with `release`.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub set: Value,
    /// A mix version's only: controls given back to the recorded moves from here, each
    /// its keys by dots from the top (`channels.2.fader`, `main.fader`, `channels.2`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub release: Vec<String>,
}

/// The moves `moves_set` takes out before it adds its own: those in a span (seconds),
/// of a channel and/or a control.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MovesSpan {
    /// The span's start and end, seconds from the recording's start (both in it).
    pub from: f64,
    pub to: f64,
    /// A channel, from 1; absent: every channel (and the rest of the desk).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<usize>,
    /// A control's keys by dots (`fader`, `mute`, `eq`, `sends.2.level`); absent: all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<String>,
}

/// A channel and/or a control: the moves of which to answer, take out or leave to the
/// hand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Select {
    /// A channel, from 1; absent: every channel (and, with `control`, that path from the
    /// top too: `main.fader`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<usize>,
    /// A control's keys in a channel's settings, by dots (`fader`, `mute`, `eq`,
    /// `sends.2.level`); absent: all of the channel's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<String>,
}

impl Select {
    /// Neither a channel nor a control: everything.
    pub fn all(&self) -> bool {
        self.channel.is_none() && self.control.is_none()
    }

    /// Whether the leaf at `keys` is one of these (a control's whole value counted, and
    /// a part of it).
    pub fn matches(&self, keys: &[String]) -> bool {
        let ctl: Vec<&str> = self
            .control
            .as_deref()
            .map(|c| c.split('.').filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let in_channel = keys.first().is_some_and(|k| k == "channels");
        match self.channel {
            Some(n) => {
                in_channel
                    && keys
                        .get(1)
                        .is_some_and(|i| *i == n.wrapping_sub(1).to_string())
                    && related(&keys[2..], &ctl)
            }
            None => {
                ctl.is_empty()
                    || (in_channel && keys.len() > 2 && related(&keys[2..], &ctl))
                    || related(keys, &ctl)
            }
        }
    }
}

/// Whether one of two key lists starts with the other.
fn related(a: &[String], b: &[&str]) -> bool {
    a.iter().zip(b).all(|(x, y)| x == y)
}

/// Whether `keys` is under one of `ignore`.
pub fn ignored(ignore: &[Select], keys: &[String]) -> bool {
    ignore.iter().any(|s| s.matches(keys))
}

/// Whether a leaf is one a playback sets (not a plugin's state's mark).
pub fn replayable(keys: &[String]) -> bool {
    keys.last().is_none_or(|k| k != PLUGIN_STATE)
}

/// The merge patch from `a` to `b` (RFC 7386, arrays of one length element by element):
/// `None` when they are equal.
pub fn diff(a: &Value, b: &Value) -> Option<Value> {
    if a == b {
        return None;
    }
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let mut out = Map::new();
            for (k, vb) in y {
                match x.get(k) {
                    Some(va) => {
                        if let Some(d) = diff(va, vb) {
                            out.insert(k.clone(), d);
                        }
                    }
                    None => {
                        out.insert(k.clone(), vb.clone());
                    }
                }
            }
            for k in x.keys().filter(|k| !y.contains_key(*k)) {
                out.insert(k.clone(), Value::Null);
            }
            Some(Value::Object(out))
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            let out: Map<String, Value> = x
                .iter()
                .zip(y)
                .enumerate()
                .filter_map(|(i, (va, vb))| diff(va, vb).map(|d| (i.to_string(), d)))
                .collect();
            Some(Value::Object(out))
        }
        _ => Some(b.clone()),
    }
}

/// `patch` merged into `target` (RFC 7386; an object onto an array sets its elements by
/// index, those it doesn't have left out). Plugins' state marks are skipped.
pub fn apply(target: &mut Value, patch: &Value) {
    let Value::Object(p) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() && !target.is_array() {
        *target = Value::Object(Map::new());
    }
    match target {
        Value::Array(a) => {
            for (k, v) in p {
                if let Some(e) = k.parse::<usize>().ok().and_then(|i| a.get_mut(i)) {
                    apply(e, v);
                }
            }
        }
        Value::Object(t) => {
            for (k, v) in p {
                if k == PLUGIN_STATE {
                    continue;
                }
                if v.is_null() {
                    t.remove(k);
                } else {
                    apply(t.entry(k.clone()).or_insert(Value::Null), v);
                }
            }
        }
        _ => {}
    }
}

/// A patch's leaves: each one's keys and value (an empty object is a leaf).
pub fn leaves(patch: &Value) -> Vec<(Keys, Value)> {
    fn walk(v: &Value, at: &mut Keys, out: &mut Vec<(Keys, Value)>) {
        match v {
            Value::Object(m) if !m.is_empty() => {
                for (k, x) in m {
                    at.push(k.clone());
                    walk(x, at, out);
                    at.pop();
                }
            }
            _ if !at.is_empty() => out.push((at.clone(), v.clone())),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(patch, &mut Vec::new(), &mut out);
    out
}

/// `moves` moved along a timeline by `place` (a leaf's keys and a sample: where that
/// sample is now), in order: a move whose leaves go to other places split by place.
pub fn moved(moves: Vec<Move>, place: impl Fn(&[String], u64) -> u64) -> Vec<Move> {
    let mut out = Vec::with_capacity(moves.len());
    for m in moves {
        let mut by_at: BTreeMap<u64, Vec<(Keys, Value)>> = BTreeMap::new();
        for (k, v) in leaves(&m.set) {
            by_at.entry(place(&k, m.at)).or_default().push((k, v));
        }
        if by_at.len() <= 1 && by_at.keys().all(|at| *at == m.at) {
            out.push(m);
            continue;
        }
        out.extend(by_at.into_iter().map(|(at, l)| Move {
            at,
            set: from_leaves(l),
        }));
    }
    // (Stable: those at one sample stay in their order.)
    out.sort_by_key(|m| m.at);
    out
}

/// Moves made by hand while the sound played on without a jump: a locate, or a loop's turn,
/// ends one stretch and begins another.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Stretch {
    /// Which one it is, of those of its touch.
    pub id: u64,
    /// The sample it was played to (0: not known, its last move then).
    pub until: u64,
    pub moves: Vec<Move>,
}

/// What a hand did to a leaf from sample `from` to `to` (both in).
struct Span {
    from: u64,
    to: u64,
    moves: Vec<(u64, Value)>,
}

impl Span {
    /// What is left of it outside `from` to `to`, played again later; `held`: with the value
    /// it had there set again after.
    fn without(self, from: u64, to: u64, held: bool) -> Vec<Span> {
        if self.to < from || self.from > to {
            return vec![self];
        }
        let part = |keep: &dyn Fn(u64) -> bool| -> Vec<(u64, Value)> {
            let all = self.moves.iter().filter(|m| keep(m.0));
            all.cloned().collect()
        };
        let mut out = Vec::new();
        if self.from < from {
            out.push(Span {
                from: self.from,
                to: from - 1,
                moves: part(&|at| at < from),
            });
        }
        if self.to > to {
            let next = to + 1;
            let mut moves = part(&|at| at > to);
            if held
                && moves.first().is_none_or(|m| m.0 > next)
                && let Some((_, v)) = part(&|at| at <= to).pop()
            {
                moves.insert(0, (next, v));
            }
            out.push(Span {
                from: next,
                to: self.to,
                moves,
            });
        }
        out
    }
}

/// The spans of each leaf the `stretches` change, none over another (what was played again
/// goes by the last time): in each stretch from the leaf's first move to its last, or
/// (`held`) to where the stretch was played to.
fn spans(stretches: &[Stretch], held: bool) -> BTreeMap<Keys, Vec<Span>> {
    let mut out: BTreeMap<Keys, Vec<Span>> = BTreeMap::new();
    for s in stretches {
        let mut by_leaf: BTreeMap<Keys, Vec<(u64, Value)>> = BTreeMap::new();
        for m in &s.moves {
            for (k, v) in leaves(&m.set) {
                by_leaf.entry(k).or_default().push((m.at, v));
            }
        }
        for (k, mut moves) in by_leaf {
            moves.sort_by_key(|m| m.0);
            let (Some(&(from, _)), Some(&(last, _))) = (moves.first(), moves.last()) else {
                continue;
            };
            let to = if held { last.max(s.until) } else { last };
            let all = out.entry(k).or_default();
            *all = std::mem::take(all)
                .into_iter()
                .flat_map(|b| b.without(from, to, held))
                .collect();
            all.push(Span { from, to, moves });
        }
    }
    out
}

/// The moves of `spans`, those at one sample as one, in order.
fn spans_moves(spans: BTreeMap<Keys, Vec<Span>>) -> Vec<Move> {
    let mut by_at: BTreeMap<u64, BTreeMap<Keys, Value>> = BTreeMap::new();
    for (k, all) in spans {
        for (at, v) in all.into_iter().flat_map(|s| s.moves) {
            by_at.entry(at).or_default().insert(k.clone(), v);
        }
    }
    by_at
        .into_iter()
        .map(|(at, l)| Move {
            at,
            set: from_leaves(l),
        })
        .collect()
}

/// A patch made of leaves.
pub fn from_leaves(leaves: impl IntoIterator<Item = (Keys, Value)>) -> Value {
    fn put(t: &mut Value, keys: &[String], v: Value) {
        let Some((k, rest)) = keys.split_first() else {
            *t = v;
            return;
        };
        if !t.is_object() {
            *t = Value::Object(Map::new());
        }
        if let Value::Object(m) = t {
            put(m.entry(k.clone()).or_insert(Value::Null), rest, v);
        }
    }
    let mut root = Value::Object(Map::new());
    for (k, v) in leaves {
        put(&mut root, &k, v);
    }
    root
}

/// The leaves of `patch` that `keep` keeps, as a patch (`None`: none kept).
pub fn filter(patch: &Value, keep: impl Fn(&[String]) -> bool) -> Option<Value> {
    let kept: Vec<(Keys, Value)> = leaves(patch).into_iter().filter(|(k, _)| keep(k)).collect();
    (!kept.is_empty()).then(|| from_leaves(kept))
}

/// Every insert chain of the settings, in one order for settings of one shape.
fn insert_lists(s: &mut Settings) -> Vec<&mut Vec<Insert>> {
    let mut v: Vec<&mut Vec<Insert>> = s.channels.iter_mut().map(|c| &mut c.inserts).collect();
    v.extend([
        &mut s.main.inserts,
        &mut s.monitor.inserts,
        &mut s.stream.inserts,
    ]);
    v.extend(
        s.aux
            .iter_mut()
            .chain(&mut s.groups)
            .chain(&mut s.matrix)
            .chain(&mut s.fx)
            .map(|b| &mut b.inserts),
    );
    v
}

/// Plugins' states out of two settings: none in `a`, and in `b` a mark where one changed.
fn mark_states(a: &mut Settings, b: &mut Settings) {
    let la = insert_lists(a);
    for (k, list) in insert_lists(b).into_iter().enumerate() {
        let before = la.get(k);
        for (i, ins) in list.iter_mut().enumerate() {
            let changed = match before.and_then(|l| l.get(i)) {
                Some(was) => was.state != ins.state,
                None => !ins.state.is_empty(),
            };
            ins.state = if changed {
                PluginState::from(CHANGED)
            } else {
                PluginState::default()
            };
        }
    }
    for l in la {
        l.iter_mut().for_each(|i| i.state.clear());
    }
}

/// The marks [`mark_states`] left in a patch made `"plugin_state": true`; unchanged
/// states taken out.
fn state_marks(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if k != "inserts" {
                    state_marks(x);
                    continue;
                }
                let items: Vec<&mut Value> = match x {
                    Value::Array(a) => a.iter_mut().collect(),
                    Value::Object(o) => o.values_mut().collect(),
                    _ => Vec::new(),
                };
                for it in items {
                    if let Value::Object(o) = it
                        && o.remove("state").is_some_and(|s| s == CHANGED)
                    {
                        o.insert(PLUGIN_STATE.into(), Value::Bool(true));
                    }
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(state_marks),
        _ => {}
    }
}

/// Plugins' saved states taken out of settings as JSON (they are not moves).
pub fn strip_states(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if k == "inserts" {
                    for it in x.as_array_mut().into_iter().flatten() {
                        if let Value::Object(o) = it {
                            o.remove("state");
                        }
                    }
                } else {
                    strip_states(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(strip_states),
        _ => {}
    }
}

/// Settings as JSON, their plugins' states left out.
pub fn value_of(s: &Settings) -> Result<Value, String> {
    let mut s = s.clone();
    insert_lists(&mut s)
        .into_iter()
        .for_each(|l| l.iter_mut().for_each(|i| i.state.clear()));
    serde_json::to_value(&s).map_err(|e| e.to_string())
}

/// Every field of the settings but the channels, given to `$each` (one not named here
/// doesn't compile).
macro_rules! sections {
    ($s:expr, $each:ident: $($field:ident)*) => {
        let Settings { channels: _, $($field: _),* } = $s;
        $($each!($field);)*
    };
}

/// The move from `before` to `after`: what of a mix changed, plugins' states as marks;
/// `None` when nothing did.
pub fn change(before: &Settings, after: &Settings) -> Option<Value> {
    let (mut a, mut b) = (before.clone(), after.clone());
    mark_states(&mut a, &mut b);
    // Only the sections that differ made into JSON, and of the channels only those that
    // do: a fader's step turned the whole of both settings into JSON to find the one
    // number changed.
    let mut d = Map::new();
    if a.channels.len() == b.channels.len() {
        let channels: Map<String, Value> = a
            .channels
            .iter()
            .zip(&b.channels)
            .enumerate()
            .filter(|(_, (x, y))| x != y)
            .filter_map(|(i, (x, y))| {
                let (x, y) = (serde_json::to_value(x).ok()?, serde_json::to_value(y).ok()?);
                diff(&x, &y).map(|d| (i.to_string(), d))
            })
            .collect();
        if !channels.is_empty() {
            d.insert("channels".into(), Value::Object(channels));
        }
    } else {
        let x = serde_json::to_value(&a.channels).ok()?;
        let y = serde_json::to_value(&b.channels).ok()?;
        d.extend(diff(&x, &y).map(|p| ("channels".to_owned(), p)));
    }
    macro_rules! section {
        ($field:ident) => {
            if !NOT_MIX.contains(&stringify!($field)) && a.$field != b.$field {
                let x = serde_json::to_value(&a.$field).ok()?;
                let y = serde_json::to_value(&b.$field).ok()?;
                d.extend(diff(&x, &y).map(|p| (stringify!($field).to_owned(), p)));
            }
        };
    }
    sections!(&a, section:
        main aux dca groups matrix fx mute_groups talkback buttons monitor stream solo_afl
        auto_park block rate outputs automix duckers afv output_delay last_stage x32
        endpoints iem_mixes iem_control iem_meter_hz iem_frame_ms includes_iem feedback
        player_patch
        record_format recordings_place edit_history_max edit_cut_fade_ms osc_client_keep_s
        behind_ms level_ramp_ms net_wait net_wait_ms net_safety_pct mdns_fallback net_kept_days
        clock_held_max clock_restarted_keep_s sound_missing_clear_s
        record_gap_max_s record_buffer_s record_buffer_mb record_late_s record_late_clear_s
        plugins_run_without_failed
        plugins_sleep plugins_sleep_after_s plugins_over_share
    );
    if d.is_empty() {
        return None;
    }
    let mut d = Value::Object(d);
    state_marks(&mut d);
    filter(&d, |k| !k.iter().any(|x| LISTENING.contains(&x.as_str())))
}

/// The patch that brings `now` to `target` on the leaves `keep` keeps.
pub fn toward(now: &Value, target: &Value, keep: impl Fn(&[String]) -> bool) -> Option<Value> {
    filter(&diff(now, target)?, keep)
}

/// When every one of `patches` sets parts of channels `s` has and nothing else: each
/// channel's patch, in order.
fn channel_patches<'a>(s: &Settings, patches: &'a [Value]) -> Option<Vec<(usize, &'a Value)>> {
    let mut out = Vec::new();
    for p in patches {
        let m = p.as_object().filter(|m| m.len() == 1)?;
        for (k, v) in m.get("channels")?.as_object()? {
            let i = k.parse::<usize>().ok().filter(|i| *i < s.channels.len())?;
            out.push((i, v.is_object().then_some(v)?));
        }
    }
    Some(out)
}

/// `patches` applied to settings, in order: each plugin's saved state kept where the same
/// plugin is in the same place. The settings left as they were on an error.
pub fn apply_to(s: &mut Settings, patches: &[Value]) -> Result<(), String> {
    let mut work = s.clone();
    let kept: Vec<Vec<(String, PluginState)>> = insert_lists(&mut work)
        .into_iter()
        .map(|l| {
            l.iter_mut()
                .map(|i| (i.key.clone(), std::mem::take(&mut i.state)))
                .collect()
        })
        .collect();
    let mut new = match channel_patches(&work, patches) {
        // Patches of channels alone (a fader, a mute, a send: nearly every move): those
        // channels through JSON, not the whole desk for one number.
        Some(of) => {
            for (i, p) in of {
                let mut v = serde_json::to_value(&work.channels[i]).map_err(|e| e.to_string())?;
                apply(&mut v, p);
                work.channels[i] = serde_json::from_value(v).map_err(|e| e.to_string())?;
            }
            work
        }
        None => {
            let mut v = serde_json::to_value(&work).map_err(|e| e.to_string())?;
            for p in patches {
                apply(&mut v, p);
            }
            serde_json::from_value(v).map_err(|e| e.to_string())?
        }
    };
    for (l, k) in insert_lists(&mut new).into_iter().zip(kept) {
        for (i, (key, state)) in l.iter_mut().zip(k) {
            if i.key == key && i.state.is_empty() {
                i.state = state;
            }
        }
    }
    *s = new;
    Ok(())
}

/// Changes as they come, written as moves: each leaf at most once in [`COALESCE_MS`] (the
/// latest value held back meanwhile, written when its time comes). Where a leaf's place goes
/// back (a locate, a section looped, a gap opened on some lanes), it starts anew there. (The
/// next change was held back, and written after the one before, at that later place.)
pub struct Coalescer {
    window: u64,
    /// Each leaf's last move's sample, and its last change's (written yet or not).
    last: HashMap<Keys, (u64, u64)>,
    /// Leaves held back: each one's latest value and its sample.
    held: BTreeMap<Keys, (u64, Value)>,
}

impl Coalescer {
    pub fn new(rate: u32) -> Coalescer {
        Coalescer {
            window: (u64::from(rate) * COALESCE_MS / 1000).max(1),
            last: HashMap::new(),
            held: BTreeMap::new(),
        }
    }

    /// The change `patch` at sample `at`: the moves to write now.
    pub fn push(&mut self, at: u64, patch: &Value) -> Vec<Move> {
        let now = leaves(patch);
        let window = self.window;
        // Those this change gives at a place before their last: what is held of them belongs
        // to the later place, and is written there.
        let back: Vec<Keys> = now
            .iter()
            .map(|(k, _)| k)
            .filter(|k| self.last.get(*k).is_some_and(|&(_, came)| at < came))
            .cloned()
            .collect();
        let mut out = self.write(back.clone());
        for k in &back {
            self.last.remove(k);
        }
        // Those held whose time has come (and that this change doesn't give again).
        let due: Vec<Keys> = self
            .held
            .keys()
            .filter(|k| !now.iter().any(|(n, _)| n == *k))
            .filter(|k| self.last.get(*k).is_none_or(|&(w, _)| w + window <= at))
            .cloned()
            .collect();
        out.extend(self.write(due));
        let mut free = Vec::new();
        for (k, v) in now {
            match self.last.get_mut(&k) {
                Some((w, came)) if *w + window > at => {
                    *came = at;
                    self.held.insert(k, (at, v));
                }
                _ => {
                    self.held.remove(&k);
                    self.last.insert(k.clone(), (at, at));
                    free.push((k, v));
                }
            }
        }
        if !free.is_empty() {
            out.push(Move {
                at,
                set: from_leaves(free),
            });
        }
        out
    }

    /// Its samples moved along a timeline by `place` (a leaf's keys and a sample: where
    /// that sample is now).
    pub fn moved(&mut self, place: impl Fn(&[String], u64) -> u64) {
        for (k, (at, _)) in &mut self.held {
            *at = place(k, *at);
        }
        for (k, (at, came)) in &mut self.last {
            *at = place(k, *at);
            *came = place(k, *came);
        }
    }

    /// Every leaf held back, as moves.
    pub fn flush(&mut self) -> Vec<Move> {
        let all: Vec<Keys> = self.held.keys().cloned().collect();
        self.write(all)
    }

    /// Leaves `keys` out of those held, as moves: each at its sample, or a window after
    /// its last move when that is later; in order.
    fn write(&mut self, keys: Vec<Keys>) -> Vec<Move> {
        let mut by_at: BTreeMap<u64, Vec<(Keys, Value)>> = BTreeMap::new();
        for k in keys {
            if let Some((came, v)) = self.held.remove(&k) {
                let last = self.last.get(&k);
                let at = last.map_or(came, |&(w, _)| came.max(w + self.window));
                self.last.insert(k.clone(), (at, came));
                by_at.entry(at).or_default().push((k, v));
            }
        }
        by_at
            .into_iter()
            .map(|(at, l)| Move {
                at,
                set: from_leaves(l),
            })
            .collect()
    }
}

/// Where the whole lines of `b` end: after its last line end, or at its own end when what
/// follows is a whole line but for that (a part of an object is never JSON).
fn lines_end(b: &[u8]) -> usize {
    let end = b.iter().rposition(|c| *c == b'\n').map_or(0, |i| i + 1);
    match serde_json::from_slice::<serde::de::IgnoredAny>(&b[end..]) {
        Ok(_) => b.len(),
        Err(_) => end,
    }
}

/// A recording's moves, as `moves.jsonl` holds them.
#[derive(Debug, Clone, PartialEq)]
pub struct Log {
    /// The recording's rate (samples a second).
    pub rate: u32,
    /// The file in the recording's folder the moves change.
    pub base: String,
    /// In order of their samples (those at one sample in the file's order).
    pub moves: Vec<Move>,
}

impl Log {
    pub fn new(rate: u32) -> Log {
        Log {
            rate,
            base: BASE.into(),
            moves: Vec::new(),
        }
    }

    /// The moves in `text` (lines that aren't moves skipped: a torn last one); `rate`
    /// when the file doesn't say.
    pub fn parse(text: &str, rate: u32) -> Log {
        let mut l = Log::new(rate);
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if v.get("set").is_none() {
                if let Some(r) = v["rate"].as_u64().and_then(|r| u32::try_from(r).ok()) {
                    l.rate = r;
                }
                if let Some(b) = v["base"].as_str() {
                    l.base = b.to_owned();
                }
                continue;
            }
            if let Some(at) = v["at"].as_u64() {
                l.moves.push(Move {
                    at,
                    set: v["set"].clone(),
                });
            }
        }
        l.sort();
        l
    }

    /// The moves of the recording in `dir`: `None` when it has none.
    pub fn load(dir: &Path, rate: u32) -> io::Result<Option<Log>> {
        Ok(Log::load_to(dir, rate)?.map(|(l, _)| l))
    }

    /// [`Log::load`], with the bytes of the file its lines take: where
    /// [`Log::read_on`] goes on.
    pub fn load_to(dir: &Path, rate: u32) -> io::Result<Option<(Log, u64)>> {
        match idn_common::fsutil::read_capped(&dir.join(FILE), FILE_MAX) {
            Ok(b) => {
                let log = Log::parse(&String::from_utf8_lossy(&b), rate);
                Ok(Some((log, lines_end(&b) as u64)))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The moves written to the file in `dir` after its first `from` bytes (a line's
    /// end), and where the next ones start: a half line at the end is left for then.
    /// `None` when the file is gone or shorter than that: it is another one.
    pub fn read_on(dir: &Path, from: u64) -> io::Result<Option<(Vec<Move>, u64)>> {
        let mut f = match File::open(dir.join(FILE)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if f.metadata()?.len() < from {
            return Ok(None);
        }
        f.seek(SeekFrom::Start(from))?;
        let mut b = Vec::new();
        f.take(FILE_MAX).read_to_end(&mut b)?;
        let end = lines_end(&b);
        let log = Log::parse(&String::from_utf8_lossy(&b[..end]), 0);
        Ok(Some((log.moves, from + end as u64)))
    }

    /// As the file holds it.
    pub fn text(&self) -> String {
        let mut t = header(self.rate, &self.base);
        t.push('\n');
        for m in &self.moves {
            t.push_str(&m.line());
            t.push('\n');
        }
        t
    }

    /// Written whole into `dir` (through a temporary file), the file it replaces kept as
    /// [`BACKUP`].
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let path = dir.join(FILE);
        idn_common::fsutil::keep_as(&path, &dir.join(BACKUP))?;
        idn_common::fsutil::write_atomic(&path, self.text().as_bytes())
    }

    /// The base settings' file name, when it is a file in the recording's folder.
    pub fn base_file(&self) -> &str {
        let b = self.base.as_str();
        if b.is_empty() || b.starts_with('.') || b.contains(['/', '\\', ':', '\0']) {
            BASE
        } else {
            b
        }
    }

    /// Seconds as samples at the recording's rate.
    pub fn samples(&self, s: f64) -> Result<u64, String> {
        if !s.is_finite() || s < 0.0 {
            return Err("seconds from the recording's start, 0 or more".into());
        }
        Ok((s * f64::from(self.rate)).round() as u64)
    }

    /// Samples as seconds.
    pub fn secs(&self, at: u64) -> f64 {
        at as f64 / f64::from(self.rate.max(1))
    }

    /// In order of their samples (stable: a later one at a sample still wins).
    pub fn sort(&mut self) {
        self.moves.sort_by_key(|m| m.at);
    }

    /// The moves from sample `from` to `to` (both in), of `sel` only: at most `max`, and
    /// whether there were more.
    pub fn select(&self, from: u64, to: u64, sel: &Select, max: usize) -> (Vec<Move>, bool) {
        let mut out = Vec::new();
        for m in self.moves.iter().filter(|m| (from..=to).contains(&m.at)) {
            let set = if sel.all() {
                Some(m.set.clone())
            } else {
                filter(&m.set, |k| sel.matches(k))
            };
            if let Some(set) = set {
                if out.len() == max {
                    return (out, true);
                }
                out.push(Move { at: m.at, set });
            }
        }
        (out, false)
    }

    /// The leaves `matches` names taken out of the moves from sample `from` to `to` (both
    /// in); moves left empty go.
    pub fn remove(&mut self, from: u64, to: u64, matches: impl Fn(&[String]) -> bool) {
        self.moves.retain_mut(|m| {
            if !(from..=to).contains(&m.at) {
                return true;
            }
            match filter(&m.set, |k| !matches(k)) {
                Some(set) => {
                    m.set = set;
                    true
                }
                None => false,
            }
        });
    }

    /// Moves added, in order (after those at the same sample).
    pub fn add(&mut self, moves: impl IntoIterator<Item = Move>) {
        self.moves.extend(moves);
        self.sort();
    }

    /// Moves made by hand over these ("touch"): for each leaf a stretch changes, its moves
    /// from the stretch's first change to its last taken out, then theirs added. (A touch was
    /// one span however it was located: what lay between two places, never played, went.)
    pub fn merge(&mut self, overlay: &[Stretch]) {
        let spans = spans(overlay, false);
        for (k, all) in &spans {
            for s in all {
                self.remove(s.from, s.to, |q| q.starts_with(k));
            }
        }
        self.add(spans_moves(spans));
    }
}

/// Moves appended to a recording's file as they come.
pub struct Appender {
    path: PathBuf,
    rate: u32,
    out: Option<BufWriter<File>>,
}

impl Appender {
    /// For the recording in `dir` at `rate`; the file made with the first move.
    pub fn new(dir: &Path, rate: u32) -> Appender {
        Appender {
            path: dir.join(FILE),
            rate,
            out: None,
        }
    }

    /// One move, as a line (buffered: on disk at [`Appender::sync`]).
    pub fn put(&mut self, m: &Move) -> io::Result<()> {
        if self.out.is_none() {
            let mut f = OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(&self.path)?;
            let len = f.metadata()?.len();
            let mut w = String::new();
            if len == 0 {
                w.push_str(&header(self.rate, BASE));
                w.push('\n');
            } else {
                // A torn last line ended, so the next starts a line of its own.
                f.seek(SeekFrom::Start(len - 1))?;
                let mut last = [0u8];
                f.read_exact(&mut last)?;
                if last[0] != b'\n' {
                    w.push('\n');
                }
            }
            let mut b = BufWriter::new(f);
            b.write_all(w.as_bytes())?;
            self.out = Some(b);
        }
        if let Some(b) = &mut self.out {
            b.write_all(m.line().as_bytes())?;
            b.write_all(b"\n")?;
        }
        Ok(())
    }

    /// What was put, on the disk.
    pub fn sync(&mut self) -> io::Result<()> {
        if let Some(b) = &mut self.out {
            b.flush()?;
            b.get_ref().sync_data()?;
        }
        Ok(())
    }
}

/// A recording's moves for playback: the settings at any sample, and the moves between
/// two.
pub struct Player {
    base: Value,
    moves: Vec<Move>,
    /// The settings after the first N moves, every `step` moves; [`CHECKPOINTS_MAX`] at
    /// most (each is a whole desk).
    checkpoints: Vec<(usize, Value)>,
    step: usize,
    /// The leaves the moves set.
    automated: BTreeSet<Keys>,
}

impl Player {
    /// `log`'s moves over `base` (the settings at the start, as JSON).
    pub fn new(mut base: Value, log: Log) -> Player {
        strip_states(&mut base);
        let mut p = Player {
            base,
            moves: Vec::new(),
            checkpoints: Vec::new(),
            step: CHECKPOINT_MOVES,
            automated: BTreeSet::new(),
        };
        p.append(log.moves);
        p
    }

    /// Moves added, each after those at its sample: as if they had been in the log.
    pub fn append(&mut self, mut more: Vec<Move>) {
        more.sort_by_key(|m| m.at);
        let Some(first) = more.first().map(|m| m.at) else {
            return;
        };
        self.automated.extend(
            more.iter()
                .flat_map(|m| leaves(&m.set))
                .map(|(k, _)| k)
                .filter(|k| replayable(k)),
        );
        // (A control's value held back is written after moves made later: some may fall
        // before the last ones here. The settings kept from there on are made again.)
        let from = self.moves.partition_point(|m| m.at <= first);
        let between = from < self.moves.len();
        self.moves.append(&mut more);
        if between {
            self.moves[from..].sort_by_key(|m| m.at);
        }
        self.checkpoints.retain(|(n, _)| *n <= from);
        self.keep_checkpoints();
    }

    /// The settings kept every `step` moves up to the last one; when there are too many,
    /// every second one goes and the step doubles.
    fn keep_checkpoints(&mut self) {
        loop {
            let last = self.checkpoints.last();
            let n = last.map_or(0, |(n, _)| *n);
            let next = n + self.step;
            if next > self.moves.len() {
                return;
            }
            if self.checkpoints.len() >= CHECKPOINTS_MAX {
                let mut i = 0;
                self.checkpoints.retain(|_| {
                    i += 1;
                    i % 2 == 0
                });
                self.step *= 2;
                continue;
            }
            let mut v = last.map_or_else(|| self.base.clone(), |(_, v)| v.clone());
            for m in &self.moves[n..next] {
                apply(&mut v, &m.set);
            }
            self.checkpoints.push((next, v));
        }
    }

    pub fn len(&self) -> usize {
        self.moves.len()
    }

    pub fn is_empty(&self) -> bool {
        self.moves.is_empty()
    }

    /// The settings at sample `t`: the base with every move up to `t` (in) applied.
    pub fn at(&self, t: u64) -> Value {
        let k = self.moves.partition_point(|m| m.at <= t);
        let (from, mut v) = self
            .checkpoints
            .iter()
            .rev()
            .find(|(n, _)| *n <= k)
            .map_or_else(|| (0, self.base.clone()), |(n, v)| (*n, v.clone()));
        for m in &self.moves[from..k] {
            apply(&mut v, &m.set);
        }
        v
    }

    /// The moves after sample `after`, up to `upto` (in).
    pub fn due(&self, after: u64, upto: u64) -> &[Move] {
        let a = self.moves.partition_point(|m| m.at <= after);
        let b = self.moves.partition_point(|m| m.at <= upto).max(a);
        &self.moves[a..b]
    }

    /// Whether a move sets the leaf at `keys`, a part of it, or a whole it is part of.
    pub fn automated(&self, keys: &[String]) -> bool {
        (1..=keys.len()).any(|n| self.automated.contains(&keys[..n]))
            || self
                .automated
                .range::<[String], _>((Bound::Included(keys), Bound::Unbounded))
                .next()
                .is_some_and(|k| k.starts_with(keys))
    }
}

mod version;
pub use version::{DEFAULT_VERSION, Held, LOCAL_FOLDER, Store, Version, VersionLine, local_dir};

#[cfg(test)]
mod tests;
