//! What a caller may do and see on the desk (idn-site-manager.md §SM.3.5, spec §M.25): everything
//! (`control`, this machine, OSC, a surface, the hosting program), reading only (`read`),
//! one bus (`bus:…`): the channels' sends into it and its own master, with the state,
//! meters and control limits cut down to that bus; or one IEM mix (`iem:<mix id>`,
//! §M.26): that mix's changes alone, the state cut down to the IEM channels and that mix.
//!
//! A `bus:` scope names its bus as `main`, `aux:N`, `group:N`, `matrix:N` or `name:NAME`
//! (a bare `NAME` is the same: `bus:stream`). A name is found when it is checked, among
//! the main, aux, group and matrix buses' names, by its letters and digits alone (case
//! and the rest ignored: `bus:name:live-stream` is the bus named "Live Stream"); a name
//! no bus has, or more than one has, allows nothing.

use super::*;
use crate::desk::{AUX, GROUPS, MATRIX, bus_strip};
use idn_open_protocol::trust::token::Scope;
use idn_web::Who;

/// The bus a `bus:` scope names (the part after `bus:`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusSel {
    Main,
    /// The stream bus.
    Stream,
    /// From 1.
    Aux(usize),
    Group(usize),
    Matrix(usize),
    /// By its name, as [`name_key`] gives it.
    Named(String),
}

/// A name as compared: its letters and digits in lower case, every run of anything else
/// one `-` ("Live Stream", "live_stream" and "LIVE-STREAM" are all `live-stream`).
pub fn name_key(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

impl BusSel {
    /// `main`, `stream`, `aux:N` (1–16), `group:N` (1–8), `matrix:N` (1–8), `name:NAME` or
    /// `NAME`.
    pub fn parse(s: &str) -> Result<BusSel, String> {
        let num = |n: &str, max: usize, kind: &str| {
            n.parse::<usize>()
                .ok()
                .filter(|n| (1..=max).contains(n))
                .ok_or(format!("bus:{kind}:N takes N from 1 to {max}"))
        };
        let named = |n: &str| {
            let k = name_key(n);
            if k.is_empty() {
                Err(format!("bus {s:?}: no name"))
            } else {
                Ok(BusSel::Named(k))
            }
        };
        match s.split_once(':') {
            None if s == "main" => Ok(BusSel::Main),
            None if s == "stream" => Ok(BusSel::Stream),
            None => named(s),
            Some(("aux", n)) => num(n, AUX, "aux").map(BusSel::Aux),
            Some(("group", n)) => num(n, GROUPS, "group").map(BusSel::Group),
            Some(("matrix", n)) => num(n, MATRIX, "matrix").map(BusSel::Matrix),
            Some(("name", n)) => named(n),
            _ => Err(format!(
                "bus {s:?}: main, stream, aux:N, group:N, matrix:N or name:NAME"
            )),
        }
    }

    /// The bus it is on desk `s` now: a name found on exactly one of the main, aux, group
    /// and matrix buses.
    pub fn resolve(&self, s: &Settings) -> Result<BusTarget, String> {
        let Self::Named(key) = self else {
            return Ok(match *self {
                Self::Main => BusTarget::Main,
                Self::Stream => BusTarget::Stream,
                Self::Aux(n) => BusTarget::Aux(n),
                Self::Group(n) => BusTarget::Group(n),
                Self::Matrix(n) => BusTarget::Matrix(n),
                Self::Named(_) => unreachable!(),
            });
        };
        let all = [BusTarget::Main, BusTarget::Stream]
            .into_iter()
            .chain((1..=AUX).map(BusTarget::Aux))
            .chain((1..=GROUPS).map(BusTarget::Group))
            .chain((1..=MATRIX).map(BusTarget::Matrix));
        let found: Vec<BusTarget> = all
            .filter(|t| s.bus(t.strip()).is_some_and(|b| name_key(&b.name) == *key))
            .collect();
        match found.as_slice() {
            [one] => Ok(*one),
            [] => Err(format!("no bus named {key:?} on this desk")),
            more => Err(format!(
                "{key:?} names more than one bus ({})",
                more.iter()
                    .map(|t| t.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
}

/// A bus a token is limited to, as found on the desk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusTarget {
    Main,
    Stream,
    /// From 1.
    Aux(usize),
    Group(usize),
    Matrix(usize),
}

/// What a bus token may change on its bus's own strip: its master and processing.
const BUS_KEYS: [&str; 6] = ["fader", "mute", "eq_on", "eq", "comp", "limiter"];

/// What it may change in a channel's send into an aux bus (`pan` only into a stereo one).
const SEND_KEYS: [&str; 3] = ["on", "level", "pre"];

impl BusTarget {
    /// Its bus strip (as [`crate::desk::named_bus`] gives it).
    pub fn strip(self) -> usize {
        match self {
            Self::Main => 0,
            Self::Stream => crate::desk::STREAM_STRIP,
            Self::Aux(n) => n,
            Self::Group(n) => AUX + n,
            Self::Matrix(n) => AUX + GROUPS + n,
        }
    }

    /// Its kind and number (`aux`, 5; `main`, 1).
    pub fn kind(self) -> (&'static str, usize) {
        match self {
            Self::Main => ("main", 1),
            Self::Stream => ("stream", 1),
            Self::Aux(n) => ("aux", n),
            Self::Group(n) => ("group", n),
            Self::Matrix(n) => ("matrix", n),
        }
    }

    /// `main`, `aux 5`, `group 2`, `matrix 1`.
    pub fn label(self) -> String {
        crate::desk::bus_strip_name(self.strip())
    }

    /// Its command (`{"cmd": "bus", "bus": 5}`, `{"cmd": "matrix", "matrix": 1}`).
    pub fn command(self) -> Value {
        match self.kind() {
            ("main", _) => json!({"cmd": "bus", "bus": "main"}),
            ("stream", _) => json!({"cmd": "bus", "bus": "stream"}),
            ("aux", n) => json!({"cmd": "bus", "bus": n}),
            (kind, n) => json!({"cmd": kind, kind: n}),
        }
    }

    /// It has a graphic EQ (the main, aux and matrix buses).
    fn has_geq(self) -> bool {
        !matches!(self, Self::Group(_))
    }

    /// It is stereo (an aux bus as set; the others always).
    fn stereo(self, s: &Settings) -> bool {
        match self {
            Self::Aux(n) => s.aux.get(n - 1).is_some_and(|b| b.stereo),
            _ => true,
        }
    }

    /// Whether command `cmd` with body `v` changes this bus alone: a channel's send into
    /// it (`channel`, `channels`, `send` into an aux bus), its own strip's master and
    /// processing (`bus`, `group`, `matrix`). Everything else is refused, saying why.
    pub fn permits(self, s: &Settings, cmd: &str, v: &Value) -> Result<(), String> {
        let outside = |what: &str| -> Result<(), String> {
            Err(format!(
                "outside this token's bus ({}): {what}",
                self.label()
            ))
        };
        let without = |key: &str| -> Value {
            let mut p = v.clone();
            if let Some(o) = p.as_object_mut() {
                o.remove(key);
            }
            p
        };
        match cmd {
            "channel" | "channels" => match self.channel_patch(s, &without("n")) {
                Ok(()) => Ok(()),
                Err(e) => outside(&e),
            },
            // One channel's send (§M.26's convenience): as the channel patch it makes.
            "send" => match super::iem_api::send_target(v)
                .and_then(|(_, bus)| super::iem_api::send_patch(bus, v))
            {
                Ok(p) => match self.channel_patch(s, &p) {
                    Ok(()) => Ok(()),
                    Err(e) => outside(&e),
                },
                Err(e) => outside(&e),
            },
            "bus" | "group" | "matrix" => {
                let k = if cmd == "bus" {
                    crate::desk::named_bus(&json!({ "bus": v["bus"] }))
                } else {
                    crate::desk::named_bus(v)
                };
                match k {
                    Ok(k) if k == self.strip() => match self.bus_patch(&without(cmd)) {
                        Ok(()) => Ok(()),
                        Err(e) => outside(&e),
                    },
                    Ok(k) => outside(&format!("{} is another bus", bus_strip_name(k))),
                    Err(e) => outside(&e),
                }
            }
            other => outside(&format!("{other} is not a change of this bus")),
        }
    }

    /// A channel merge patch that changes only the channel's send into this bus: `sends`
    /// with only this aux bus's element (`on`, `level`, `pre`, and `pan` into a stereo
    /// aux), `groups` with only this group's, `main` for the main bus.
    fn channel_patch(self, s: &Settings, p: &Value) -> Result<(), String> {
        let o = p.as_object().ok_or("a channel's settings")?;
        // One element of a list, the others null (left as they are).
        let only = |list: &Value, i: usize, what: &str| -> Result<Option<Value>, String> {
            let a = list
                .as_array()
                .ok_or(format!("{what}: a list, one entry per bus"))?;
            for (j, e) in a.iter().enumerate() {
                if j != i && !e.is_null() {
                    return Err(format!("{what} {}: another bus", j + 1));
                }
            }
            Ok(a.get(i).filter(|e| !e.is_null()).cloned())
        };
        for (key, val) in o {
            match (self, key.as_str()) {
                (Self::Aux(n), "sends") => {
                    let Some(send) = only(val, n - 1, "sends")? else {
                        continue;
                    };
                    let send = send.as_object().ok_or("a send's settings")?;
                    let stereo = self.stereo(s);
                    for k in send.keys() {
                        if !(SEND_KEYS.contains(&k.as_str()) || (k == "pan" && stereo)) {
                            return Err(if k == "pan" {
                                "pan: this aux bus is mono".into()
                            } else {
                                format!("a send's {k}")
                            });
                        }
                    }
                }
                (Self::Group(n), "groups") => {
                    if let Some(on) = only(val, n - 1, "groups")?
                        && !on.is_boolean()
                    {
                        return Err("groups: true or false".into());
                    }
                }
                (Self::Main, "main") => {}
                (Self::Stream, "stream") => {
                    let send = val.as_object().ok_or("stream: a send's settings")?;
                    for k in send.keys() {
                        if !(SEND_KEYS.contains(&k.as_str()) || k == "pan") {
                            return Err(format!("a send's {k}"));
                        }
                    }
                }
                (Self::Matrix(_), _) => {
                    return Err("a matrix mix takes buses, not channels".into());
                }
                (_, k) => return Err(format!("a channel's {k}")),
            }
        }
        Ok(())
    }

    /// A bus merge patch that changes only this bus's master and processing: fader, mute,
    /// EQ, compressor, limiter, graphic EQ (main, aux, matrix), sources (a matrix mix).
    fn bus_patch(self, p: &Value) -> Result<(), String> {
        let o = p.as_object().ok_or("the bus's settings")?;
        for k in o.keys() {
            let ok = BUS_KEYS.contains(&k.as_str())
                || (k == "geq" && self.has_geq())
                || (k == "sources" && matches!(self, Self::Matrix(_)));
            if !ok {
                return Err(format!("the bus's {k}"));
            }
        }
        Ok(())
    }

    /// The bus's own settings a bus token sees and changes, as the full state has them.
    fn settings_of(self, b: &Bus) -> Value {
        let all = serde_json::to_value(b).unwrap_or_default();
        let mut out = json!({});
        for k in BUS_KEYS
            .iter()
            .chain(self.has_geq().then_some(&"geq"))
            .chain(matches!(self, Self::Matrix(_)).then_some(&"sources"))
        {
            out[*k] = all[*k].clone();
        }
        out
    }

    /// The control limits for this bus (`GET /api/v1/controls` cut down): its strip's,
    /// and a send's into an aux bus.
    pub fn controls(self, s: &Settings) -> Value {
        let all = super::controls();
        let mut bus = json!({});
        for k in BUS_KEYS
            .iter()
            .chain(self.has_geq().then_some(&"geq"))
            .chain(matches!(self, Self::Matrix(_)).then_some(&"sources"))
        {
            if !all["bus"][*k].is_null() {
                bus[*k] = all["bus"][*k].clone();
            }
        }
        let mut v = json!({"off_db": all["off_db"], "bus": bus});
        if self == Self::Stream {
            v["channel"] = json!({ "stream": all["channel"]["sends"].clone() });
        }
        if let Self::Aux(_) = self {
            let mut send = all["channel"]["sends"].clone();
            if !self.stereo(s) {
                send.as_object_mut().map(|o| o.remove("pan"));
            }
            v["channel"] = json!({ "sends": send });
        }
        v
    }
}

/// What a caller may do on the desk now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    /// Everything.
    All,
    /// Reading only (the whole state), and why changes are refused: `read`, a channel
    /// still waiting for its token.
    ReadOnly(String),
    /// One bus: the scope as written, and the bus as found (or why none).
    Bus {
        scope: String,
        target: Result<BusTarget, String>,
    },
    /// IEM mixes (§M.26): the scope as written and the mixes' ids, in order.
    Iem { scope: String, mixes: Vec<String> },
}

impl Access {
    /// `who`'s on desk `s`.
    pub fn of(who: &Who, s: &Settings) -> Access {
        match &who.scope {
            Scope::Bus(b) if who.ready() => Access::Bus {
                scope: who.scope.as_string(),
                target: BusSel::parse(b).and_then(|sel| sel.resolve(s)),
            },
            Scope::Iem(m) if who.ready() => Access::Iem {
                scope: who.scope.as_string(),
                mixes: m.clone(),
            },
            _ => match who.may_change() {
                Ok(()) => Access::All,
                Err(e) => Access::ReadOnly(e.to_owned()),
            },
        }
    }

    /// Whether it sees the whole desk (not one bus or IEM mix).
    pub fn whole_desk(&self) -> bool {
        !matches!(self, Access::Bus { .. } | Access::Iem { .. })
    }
}

/// A refusal of something an IEM mix's token may not do or read (`mix`: its mixes,
/// comma-separated).
pub fn outside_mix(mix: &str, what: &str) -> String {
    format!("outside this token's IEM mix ({mix}): {what}")
}

/// Whether `who` is limited to its IEM mixes (§M.26; its reads too).
pub fn limited_to_mix(who: &Who) -> bool {
    who.ready() && matches!(who.scope, Scope::Iem(_))
}

/// Whether `who` sees only part of the desk (one bus or one IEM mix): no audit, a state of
/// its own.
pub fn limited(who: &Who) -> bool {
    limited_to_bus(who) || limited_to_mix(who)
}

/// Whether an `iem:<mix>,…` token may run `cmd` with body `v`: `iem_mix` on its own mixes
/// alone (§M.26).
fn mix_permits(mixes: &[String], cmd: &str, v: &Value) -> Result<(), String> {
    let mine = || mixes.join(",");
    match cmd {
        "iem_mix"
            if v["id"]
                .as_str()
                .is_some_and(|m| mixes.iter().any(|x| x == m)) =>
        {
            Ok(())
        }
        "iem_mix" => Err(outside_mix(&mine(), "another mix")),
        other => Err(outside_mix(
            &mine(),
            &format!("{other} is not a change of this mix"),
        )),
    }
}

/// A refusal of something a bus token may not read: `outside this token's bus: WHAT`.
pub fn outside_bus(what: &str) -> String {
    format!("outside this token's bus: {what}")
}

/// Whether `who` is limited to one bus (its reads too).
pub fn limited_to_bus(who: &Who) -> bool {
    who.ready() && matches!(who.scope, Scope::Bus(_))
}

impl Console {
    /// What `who` may do on the desk now (a bus by name found now).
    pub fn access(&self, who: &Who) -> Access {
        if let (true, Scope::Iem(m)) = (limited_to_mix(who), &who.scope) {
            return Access::Iem {
                scope: who.scope.as_string(),
                mixes: m.clone(),
            };
        }
        if !limited_to_bus(who) {
            // (The settings copied only to find a bus: not on every fader move.)
            return match who.may_change() {
                Ok(()) => Access::All,
                Err(e) => Access::ReadOnly(e.to_owned()),
            };
        }
        Access::of(who, &self.settings())
    }

    /// Whether `who` may run command `cmd` with body `v` (idn-site-manager.md §SM.3.5): `Err`
    /// with why not ("read-only", "outside this token's bus (aux 5): …"). A bus token may
    /// change the channels' sends into its bus and the bus's master; nothing else.
    pub fn permits(&self, who: &Who, cmd: &str, v: &Value) -> Result<(), String> {
        // Not a change of the desk: what a phone of `who`'s plays, checked against its
        // session ([`Console::iem_playing`]); a read token's phone says it too.
        if cmd == "iem_playing" {
            return if who.ready() {
                Ok(())
            } else {
                who.may_change().map_err(str::to_owned)
            };
        }
        if let (true, Scope::Iem(m)) = (limited_to_mix(who), &who.scope) {
            return mix_permits(m, cmd, v);
        }
        if !limited_to_bus(who) {
            return who.may_change().map_err(str::to_owned);
        }
        let s = self.settings();
        match Access::of(who, &s) {
            Access::All => Ok(()),
            Access::ReadOnly(e) => Err(e),
            Access::Iem { mixes, .. } => mix_permits(&mixes, cmd, v),
            Access::Bus { target, .. } => {
                let t = target.map_err(|e| format!("outside this token's bus ({e})"))?;
                t.permits(&s, cmd, v)
            }
        }
    }

    /// The state as `who` may see it: the whole of it ([`Console::state`]), or for a bus
    /// token [`Console::bus_state`].
    pub fn state_for(&self, who: &Who) -> Value {
        match self.access(who) {
            Access::Bus { scope, target } => self.bus_state(&scope, &target),
            Access::Iem { scope, mixes } => self.iem_token_state(&scope, &mixes),
            _ => self.state(),
        }
    }

    /// The meters as `who` may see them: all ([`Console::meters`]), or for a bus token
    /// the channels' (`ch`), the bus's two channels (`bus`: [peak, RMS] each), its
    /// compressor's and limiter's reduction (`bus_gr`) and, for the main bus, `lufs`.
    pub fn meters_for(&self, who: &Who) -> Value {
        let all = self.meters();
        match self.access(who) {
            Access::Bus { target, .. } => {
                let mut v = json!({"ch": all["ch"], "bus": null, "bus_gr": null});
                if let Ok(t) = target {
                    let first = bus_strip(t.strip()).1;
                    v["bus"] = json!([all["out"][first], all["out"][first + 1]]);
                    v["bus_gr"] = all["bus_gr"][t.strip()].clone();
                    if t == BusTarget::Main {
                        v["lufs"] = all["lufs"].clone();
                    }
                    if t == BusTarget::Stream {
                        v["lufs"] = all["stream_lufs"].clone();
                    }
                }
                v
            }
            // The IEM channels' rows, in the flow's order (§M.26).
            Access::Iem { .. } => {
                let ids = crate::iem::marked(&self.settings());
                json!({"ch": ids.iter().map(|&i| all["ch"][i].clone()).collect::<Vec<_>>()})
            }
            _ => all,
        }
    }

    /// The control limits as `who` may use them: all ([`controls`]), or a bus token's
    /// ([`BusTarget::controls`]).
    pub fn controls_for(&self, who: &Who) -> Value {
        if limited_to_mix(who) {
            return json!({"off_db": super::controls::OFF_DB, "iem_mix": controls()["iem_mix"]});
        }
        if !limited_to_bus(who) {
            return controls();
        }
        let s = self.settings();
        match Access::of(who, &s) {
            Access::Bus { target: Ok(t), .. } => t.controls(&s),
            Access::Bus { .. } => json!({"off_db": super::controls::OFF_DB}),
            _ => controls(),
        }
    }

    /// The state for a bus token (§M.25): the desk's name, version and lock; the bus
    /// (`kind`, `index`, `number`, `label`, `color`, `stereo`, `pre`, its `command`, and
    /// `settings`: fader, mute, EQ, dynamics, graphic EQ, a matrix mix's sources); each
    /// channel's name, colour, pair and its `send` into the bus (an aux bus's
    /// `{on, level, pre, pan}`; a group's or the main bus's `{on}`; none into a matrix
    /// mix); a matrix mix's sources' names. Nothing of the other buses. `error` when the
    /// scope's bus isn't on the desk (by name).
    pub fn bus_state(&self, scope: &str, target: &Result<BusTarget, String>) -> Value {
        let s = self.settings();
        let mut v = json!({
            "version": self.version(),
            "name": self.shared.cfg.name,
            "locked": self.locked(),
            "scope": scope,
            "bus": null,
            "channels": [],
            "error": null,
        });
        let t = match target {
            Ok(t) => *t,
            Err(e) => {
                v["error"] = json!(e);
                return v;
            }
        };
        let Some(b) = s.bus(t.strip()) else {
            v["error"] = json!("no such bus");
            return v;
        };
        let (kind, index) = t.kind();
        let mut bus = json!({
            "kind": kind,
            "index": index,
            "number": match kind {
                "main" => "Main".to_owned(),
                "stream" => "Stream".to_owned(),
                "aux" => format!("Aux {index}"),
                "group" => format!("Group {index}"),
                _ => format!("Matrix {index}"),
            },
            "label": b.name,
            "color": b.color,
            "stereo": t.stereo(&s),
            "command": t.command(),
            "settings": t.settings_of(b),
        });
        if let BusTarget::Aux(_) = t {
            bus["pre"] = json!(b.pre);
        }
        if let BusTarget::Matrix(_) = t {
            // The sources' names (main, aux 3, …) and their buses' names, in `sources`' order.
            bus["sources"] = json!(
                super::describe::matrix_sources(&s)
                    .into_iter()
                    .map(|m| json!({"name": m["name"], "label": m["label"]}))
                    .collect::<Vec<_>>()
            );
        }
        v["bus"] = bus;
        // (Made before the desk is taken: only filled with it held.)
        let mut active: Vec<bool> = Vec::with_capacity(s.channels.len());
        {
            let d = self.shared.desk.lock_ok();
            active.extend((0..s.channels.len()).map(|i| d.active(i)));
        }
        v["channels"] = json!(
            s.channels
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let lead = s.lead_of(i);
                    let plays = &s.channels[lead];
                    let send = match t {
                        BusTarget::Aux(n) => {
                            serde_json::to_value(plays.sends.get(n - 1)).unwrap_or_default()
                        }
                        BusTarget::Group(n) => {
                            json!({"on": plays.groups.get(n - 1).copied().unwrap_or(false)})
                        }
                        BusTarget::Main => json!({ "on": plays.main }),
                        BusTarget::Stream => {
                            serde_json::to_value(&plays.stream).unwrap_or_default()
                        }
                        BusTarget::Matrix(_) => Value::Null,
                    };
                    json!({
                        "n": i + 1,
                        "name": c.name,
                        "color": c.color,
                        // The channel whose settings it plays with (a linked pair's first).
                        "lead": lead + 1,
                        "linked": lead.is_multiple_of(2)
                            && s.channels[lead].link
                            && lead + 1 < s.channels.len(),
                        "active": active.get(i).copied().unwrap_or(false),
                        "send": send,
                    })
                })
                .collect::<Vec<_>>()
        );
        v
    }
}

#[cfg(test)]
mod tests;
