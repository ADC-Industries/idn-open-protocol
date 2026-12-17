//! OSC control (spec/extensions/idn-mixer.md §M.16): Open Sound Control 1.0 over UDP, for
//! tablet apps (TouchOSC, Open Stage Control), show controllers and scripts.
//!
//! An address is a path into the desk's settings, from 1: `/ch/3/fader -6.0`,
//! `/ch/3/eq/2/gain 3.0`, `/aux/1/mute 1`, `/ch/5/sends/2/level -10`. A value takes the
//! setting's own type (an on/off setting takes 0/1, T/F or a float a button sends); a
//! fader or send level also has `/travel` (0…1 of the panel's fader law). An address
//! with no arguments is a query: the reply has every value under it. `/subscribe`
//! (again within 10 s to stay) sends back each change made anywhere (changes made faster
//! than [`PUSH_EVERY`] go together); `/subscribe "meters"` the meters as well, ten times
//! a second. Everything sent to one address, answers and pushes alike, is held to its
//! budget ([`ANSWER_BYTES_PER_S`]). `/ch/N/preamp/gain`, `…/phantom`
//! and `…/invert` are the X32 preamp behind channel N (§M.23.1: the `preamp` command, not
//! a desk setting; `invert` is the X32 polarity, on the X32's own channel strip).
//!
//! Who is on the port (§M.38): each sender listened to, from its first message until
//! the desk's `osc_client_keep_s` after its last (or while it subscribes), and the
//! senders refused, the 16 heard last; `osc_clients` lists them, the state's `osc` counts
//! them, and `osc_client` events say who joined, left, subscribed or unsubscribed.
//!
//! [`decode`] and [`encode`] are the wire format (tested on their own); [`Osc`] serves a
//! [`Console`] on a UDP port.

use crate::engine::Console;
use crate::surface::{db_to_travel, travel_to_db};
use idn_common::sync::LockOk as _;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

pub use idn_open_protocol::osc::{Arg, Message, PACKET, decode, encode, packets};

/// How long a subscription lasts without being renewed.
pub const SUBSCRIPTION: Duration = Duration::from_secs(10);

/// A setting as an OSC argument: on/off as 0/1 (what most controls take), whole
/// numbers as ints, the rest as floats.
fn arg_of(v: &Value) -> Option<Arg> {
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
const HIDDEN: &[&str] = &["inserts", "insert_point", "state", "shown"];

/// The desk's places in the settings: an address's first parts, the settings' key, and
/// whether it is numbered.
const ROOTS: &[(&str, &str, bool)] = &[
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
const DESK: &[&str] = &[
    "solo_afl",
    "auto_park",
    "automix",
    "duckers",
    "afv",
    "output_delay",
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

fn walk(addr: &str, v: &Value, out: &mut Vec<(String, Value)>) {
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

fn is_level(addr: &str) -> bool {
    addr.ends_with("/fader") || addr.ends_with("/level")
}

/// What an address changes: the API command, its addressing (`{"n": 3}`), and the
/// path below that (`["eq", "2", "gain"]`).
type Target<'a> = (&'static str, Map<String, Value>, Vec<&'a str>);

fn target<'a>(parts: &[&'a str]) -> Result<Target<'a>, String> {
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
fn value_for(now: &Value, arg: &Arg, travel: bool) -> Result<Value, String> {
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
fn nest(path: &[&str], v: Value) -> Value {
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
fn carries_inserts(v: &Value) -> bool {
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
        ["record", "start"] => return Ok(Some(("record_start".into(), json!({})))),
        ["record", "stop"] => return Ok(Some(("record_stop".into(), json!({})))),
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
    let addr = addr.trim_end_matches('/');
    flatten(settings)
        .into_iter()
        .filter(|(a, _)| a == addr || a.starts_with(&format!("{addr}/")))
        .filter_map(|(a, v)| Some(Message::new(a, vec![arg_of(&v)?])))
        .collect()
}

struct Subscriber {
    to: SocketAddr,
    until: Instant,
    meters: bool,
    /// A new subscriber's: the desk it was sent whole (the settings and the preamps),
    /// until the out thread takes it to count its first changes from.
    welcome: Option<(Arc<Value>, Flat)>,
}

struct Shared {
    console: Arc<Console>,
    socket: UdpSocket,
    /// The UDP port it listens on.
    port: u16,
    /// The senders listened to; empty: any on this network ([`listened_to`]).
    allow: Vec<IpAddr>,
    subscribers: Mutex<Vec<Subscriber>>,
    stop: AtomicBool,
    /// The desk's settings as JSON, by the desk's version: made again only when it
    /// changed (every message serialised all of it).
    cached: Mutex<Option<(u64, Arc<Value>)>>,
    /// What each sender address has been answered lately.
    answered: Mutex<Answered>,
    /// Who is on the port (§M.38). Taken after `subscribers` when both are, never
    /// before.
    book: Mutex<Book>,
}

/// Subscribers at most (each new one is sent the whole desk).
const MAX_SUBSCRIBERS: usize = 16;

/// What is sent to one address (answers to queries, subscriptions and errors, and the
/// changes and meters pushed to a subscriber): on average at most this many bytes a
/// second. A query of `/` is answered with the whole desk, so
/// with no limit an 8-byte message from a forged address on this network made the desk
/// send hundreds of kilobytes at it, again and again.
pub const ANSWER_BYTES_PER_S: f64 = 256.0 * 1024.0;
/// The bytes one sender address may be answered at once before the rate applies (one
/// answer is always sent whole while any of it is left).
pub const ANSWER_BURST: f64 = 256.0 * 1024.0;
/// Sender addresses tracked at most; past it, a new address is answered only once an
/// old one's budget is whole again.
const MAX_ANSWERED: usize = 1024;

/// Each sender address's budget for answers: bytes left and when it was last counted.
#[derive(Default)]
struct Answered(HashMap<IpAddr, (f64, Instant)>);

impl Answered {
    /// Whether `bytes` may be sent to `ip` now (counted when so). An answer is sent
    /// whole while the budget has anything left, and may take it below nothing.
    fn take(&mut self, ip: IpAddr, bytes: usize, now: Instant) -> bool {
        let refilled = |(left, at): (f64, Instant)| {
            (left + now.saturating_duration_since(at).as_secs_f64() * ANSWER_BYTES_PER_S)
                .min(ANSWER_BURST)
        };
        if !self.0.contains_key(&ip) && self.0.len() >= MAX_ANSWERED {
            // An address whose budget is whole again is as good as untracked.
            self.0.retain(|_, b| refilled(*b) < ANSWER_BURST);
            if self.0.len() >= MAX_ANSWERED {
                return false;
            }
        }
        let b = self.0.entry(ip).or_insert((ANSWER_BURST, now));
        let left = refilled(*b);
        if left <= 0.0 {
            *b = (left, now);
            return false;
        }
        *b = (left - bytes as f64, now);
        true
    }

    /// Whether `ip`'s budget holds what is sent to it back now (spent, and not back yet).
    fn holding(&self, ip: IpAddr, now: Instant) -> bool {
        self.0.get(&ip).is_some_and(|&(left, at)| {
            left + now.saturating_duration_since(at).as_secs_f64() * ANSWER_BYTES_PER_S <= 0.0
        })
    }
}

/// Senders remembered at once at most (§M.38); past it, the one heard longest ago that
/// isn't subscribing is forgotten for a new one.
const MAX_CLIENTS: usize = 64;
/// Refused senders remembered: the ones heard last.
const MAX_REFUSED: usize = 16;

/// A sender the desk took messages from (its address and port).
#[derive(Debug, Clone)]
struct Client {
    /// Its first and its last message, Unix ms.
    first_heard: u64,
    last_heard: u64,
    /// Its last message, for the keep time.
    heard_at: Instant,
    messages: u64,
    /// The address pattern of its last message (`/ch/3/fader`; never its arguments).
    last: String,
}

/// A sender whose messages were not taken (not on the allow list, or not on this
/// network): when last heard, and how many.
#[derive(Debug, Clone)]
struct Refused {
    last_heard: u64,
    heard_at: Instant,
    messages: u64,
}

/// Who is on the port (§M.38): nothing kept across a restart.
#[derive(Default)]
struct Book {
    clients: BTreeMap<SocketAddr, Client>,
    /// By address alone, the one heard last first.
    refused: Vec<(IpAddr, Refused)>,
}

/// Seconds, to a tenth.
fn tenths(d: Duration) -> f64 {
    (d.as_secs_f64() * 10.0).round() / 10.0
}

/// The desk's handle on the OSC port serving it, while one does (§M.38): who is on it,
/// for `osc_clients` and the state. (Not held: the port holds the desk.)
#[derive(Default)]
pub(crate) struct Port(Mutex<Option<Weak<Shared>>>);

impl Port {
    fn attach(&self, sh: &Arc<Shared>) {
        *self.0.lock_ok() = Some(Arc::downgrade(sh));
    }

    /// Let go, unless another port has been attached since.
    fn detach(&self, sh: &Arc<Shared>) {
        let mut g = self.0.lock_ok();
        if g.as_ref().is_some_and(|w| w.as_ptr() == Arc::as_ptr(sh)) {
            *g = None;
        }
    }

    fn serving(&self) -> Option<Arc<Shared>> {
        self.0.lock_ok().as_ref().and_then(Weak::upgrade)
    }

    /// `osc_clients`' answer.
    pub(crate) fn clients(&self) -> Value {
        match self.serving() {
            Some(sh) => sh.clients_json(Instant::now()),
            None => json!({"port": null, "clients": [], "refused": []}),
        }
    }

    /// The state's `osc`: `{"port", "clients", "subscribers"}`.
    pub(crate) fn counts(&self) -> Value {
        match self.serving() {
            Some(sh) => sh.counts(),
            None => json!({"port": null, "clients": 0, "subscribers": 0}),
        }
    }
}

/// The shortest time between two pushes of changes to subscribers, unless
/// `IDN_OSC_PUSH_MS` says otherwise (10 to 1000 ms): changes made faster (a fader ride)
/// go out together, the newest value of each.
pub const PUSH_EVERY: Duration = Duration::from_millis(50);

/// The push interval from `IDN_OSC_PUSH_MS`'s value (`None`: not set).
fn push_every(set: Option<String>) -> Duration {
    set.and_then(|v| v.trim().parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.clamp(10, 1000)))
        .unwrap_or(PUSH_EVERY)
}

/// Every value OSC can reach, by address.
type Flat = HashMap<String, Value>;

/// What `now` has that `before` hasn't, or has otherwise (by address).
fn changes(before: &Flat, now: &Flat) -> Vec<(String, Value)> {
    now.iter()
        .filter(|(a, v)| before.get(*a) != Some(v))
        .map(|(a, v)| (a.clone(), v.clone()))
        .collect()
}

/// What the out thread keeps between rounds. The settings are flattened
/// again only when the desk's version moved; what changed waits for each subscriber in a
/// list of its own, the newest value of each address, until it is sent: changes made
/// faster than the push interval go together, and a push held back by the address's
/// budget goes once the budget is back, nothing lost.
#[derive(Default)]
struct Pusher {
    /// The settings as last flattened, and at which version; `None` while no one
    /// subscribes (a new subscriber is sent everything when it subscribes).
    flat: Option<(u64, Flat)>,
    /// The X32 preamps as last read (not in the settings, nor in the desk's version).
    preamps: Flat,
    /// What each subscriber is still to be sent.
    pending: HashMap<SocketAddr, BTreeMap<String, Value>>,
    /// New subscribers and the desk each was sent whole, for the next round.
    welcomes: Vec<(SocketAddr, Arc<Value>, Flat)>,
}

impl Pusher {
    /// No one subscribes: nothing kept.
    fn clear(&mut self) {
        *self = Pusher::default();
    }

    /// `to` subscribed and was sent the desk whole, `settings` and `preamps`: the next
    /// round sends it what changed since (the first round took the desk as it found it,
    /// and a change made between the two went to no one).
    fn welcome(&mut self, to: SocketAddr, settings: Arc<Value>, preamps: Flat) {
        self.welcomes.push((to, settings, preamps));
    }

    /// Takes the desk at `version` (`settings` read only if the version moved since last
    /// time) and the preamps now, and lists what changed for each of `subs` (those no
    /// longer subscribed are let go).
    fn update(
        &mut self,
        subs: &[SocketAddr],
        version: u64,
        settings: impl FnOnce() -> Arc<Value>,
        preamps: Flat,
    ) {
        self.pending.retain(|to, _| subs.contains(to));
        let primed = self.flat.is_some();
        let welcomes = std::mem::take(&mut self.welcomes);
        let mut changed = Vec::new();
        // (Read again for a new subscriber too: what it was sent is never newer than the
        // desk read now.)
        if !welcomes.is_empty() || self.flat.as_ref().is_none_or(|(v, _)| *v != version) {
            let now: Flat = flatten(&settings()).into_iter().collect();
            if let Some((_, before)) = &self.flat {
                changed = changes(before, &now);
            }
            self.flat = Some((version, now));
        }
        if primed {
            changed.extend(changes(&self.preamps, &preamps));
        }
        // Each new subscriber: what changed since the desk it was sent.
        if let Some((_, now)) = &self.flat {
            for (to, sent, sent_preamps) in welcomes {
                if !subs.contains(&to) {
                    continue;
                }
                let before: Flat = flatten(&sent).into_iter().collect();
                let mut since = changes(&before, now);
                since.extend(changes(&sent_preamps, &preamps));
                if !since.is_empty() {
                    self.pending.entry(to).or_default().extend(since);
                }
            }
        }
        self.preamps = preamps;
        if changed.is_empty() {
            return;
        }
        for to in subs {
            self.pending
                .entry(*to)
                .or_default()
                .extend(changed.iter().cloned());
        }
    }

    /// Sends what waits, by `send` (false: not sent now, kept for the next round);
    /// whether anything went.
    fn flush(&mut self, mut send: impl FnMut(SocketAddr, &[Message]) -> bool) -> bool {
        let mut sent = false;
        for (to, list) in &mut self.pending {
            if list.is_empty() {
                continue;
            }
            let msgs: Vec<Message> = list
                .iter()
                .filter_map(|(a, v)| Some(Message::new(a.clone(), vec![arg_of(v)?])))
                .collect();
            if send(*to, &msgs) {
                list.clear();
                sent = true;
            }
        }
        sent
    }
}

/// A sender on this network: loopback, private, link-local (IPv4), unique-local or
/// link-local (IPv6). With no allow list, only these are listened to: OSC has no
/// password, and an answer to a forged address reflects at it.
fn on_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_loopback() || v.is_private() || v.is_link_local(),
        IpAddr::V6(v) => {
            v.is_loopback()
                || (v.segments()[0] & 0xfe00) == 0xfc00
                || (v.segments()[0] & 0xffc0) == 0xfe80
                || v.to_ipv4_mapped().is_some_and(|m| on_lan(IpAddr::V4(m)))
        }
    }
}

/// Whether a sender is listened to: one of `allow` (`--osc-allow`), or with none, one on
/// this network ([`on_lan`]).
fn listened_to(allow: &[IpAddr], ip: IpAddr) -> bool {
    if allow.is_empty() {
        on_lan(ip)
    } else {
        allow.contains(&ip)
    }
}

impl Shared {
    fn new(console: Arc<Console>, socket: UdpSocket, port: u16, allow: Vec<IpAddr>) -> Shared {
        Shared {
            console,
            socket,
            port,
            allow,
            subscribers: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            cached: Mutex::new(None),
            answered: Mutex::new(Answered::default()),
            book: Mutex::new(Book::default()),
        }
    }

    /// The subscribers now.
    fn subscribing(&self) -> Vec<SocketAddr> {
        self.subscribers.lock_ok().iter().map(|s| s.to).collect()
    }

    /// A message taken from `from` at `now` (`addr`: its address pattern; `None`: a packet
    /// that couldn't be read): counted; a new sender listed (`joined`), the one heard
    /// longest ago and not subscribing forgotten for it when the list is full (`left`).
    /// The state moves only for one come or gone.
    fn heard(&self, from: SocketAddr, addr: Option<&str>, now: Instant) {
        let ms = idn_common::epoch::millis();
        {
            let mut b = self.book.lock_ok();
            if let Some(c) = b.clients.get_mut(&from) {
                c.last_heard = ms;
                c.heard_at = now;
                c.messages += 1;
                if let Some(a) = addr {
                    c.last.clear();
                    c.last.push_str(a);
                }
                return;
            }
        }
        // (The subscribers read with the book let go: they are taken first.)
        let subscribing = self.subscribing();
        let (joined, gone) = {
            let mut b = self.book.lock_ok();
            let mut gone = None;
            if b.clients.len() >= MAX_CLIENTS {
                let oldest = b
                    .clients
                    .iter()
                    .filter(|(a, _)| !subscribing.contains(*a))
                    .min_by_key(|(_, c)| c.heard_at)
                    .map(|(a, _)| *a);
                let Some(a) = oldest else { return };
                gone = b.clients.remove(&a).map(|c| (a, c));
            }
            let c = Client {
                first_heard: ms,
                last_heard: ms,
                heard_at: now,
                messages: 1,
                last: addr.unwrap_or("").to_owned(),
            };
            b.clients.insert(from, c.clone());
            (c, gone)
        };
        if let Some((a, c)) = gone {
            self.say("left", a, &c, now);
        }
        self.say("joined", from, &joined, now);
        self.console.touch();
    }

    /// A packet from `ip` not taken (not on the allow list, or not on this network):
    /// remembered among the refused, the ones heard last.
    fn refused(&self, ip: IpAddr, now: Instant) {
        let mut b = self.book.lock_ok();
        let i = b.refused.iter().position(|(a, _)| *a == ip);
        let before = i.map_or(0, |i| b.refused.remove(i).1.messages);
        b.refused.insert(
            0,
            (
                ip,
                Refused {
                    last_heard: idn_common::epoch::millis(),
                    heard_at: now,
                    messages: before + 1,
                },
            ),
        );
        b.refused.truncate(MAX_REFUSED);
    }

    /// What time does (§M.38): subscriptions not renewed end (`unsubscribed`), then the
    /// senders not heard for `keep` that don't subscribe are forgotten (`left`).
    fn sweep(&self, now: Instant, keep: Duration) {
        let ended: Vec<SocketAddr> = {
            let mut subs = self.subscribers.lock_ok();
            let ended = subs
                .iter()
                .filter(|s| s.until <= now)
                .map(|s| s.to)
                .collect();
            subs.retain(|s| s.until > now);
            ended
        };
        let subscribing = self.subscribing();
        let (ended, gone) = {
            let mut b = self.book.lock_ok();
            let ended: Vec<(SocketAddr, Client)> = ended
                .into_iter()
                .filter_map(|a| Some((a, b.clients.get(&a)?.clone())))
                .collect();
            let stale: Vec<SocketAddr> = b
                .clients
                .iter()
                .filter(|(a, c)| {
                    !subscribing.contains(*a) && now.saturating_duration_since(c.heard_at) >= keep
                })
                .map(|(a, _)| *a)
                .collect();
            let gone: Vec<(SocketAddr, Client)> = stale
                .into_iter()
                .filter_map(|a| Some((a, b.clients.remove(&a)?)))
                .collect();
            (ended, gone)
        };
        for (a, c) in &ended {
            self.say("unsubscribed", *a, c, now);
        }
        for (a, c) in &gone {
            self.say("left", *a, c, now);
        }
        if !ended.is_empty() || !gone.is_empty() {
            self.console.touch();
        }
    }

    /// A sender as `osc_clients` lists it, at `now`.
    fn client_json(&self, to: SocketAddr, c: &Client, now: Instant) -> Value {
        let sub = self
            .subscribers
            .lock_ok()
            .iter()
            .find(|s| s.to == to && s.until > now)
            .map(|s| (s.meters, s.until));
        let held = self.answered.lock_ok().holding(to.ip(), now);
        json!({
            "address": to.ip().to_string(),
            "port": to.port(),
            "first_heard": c.first_heard,
            "last_heard": c.last_heard,
            "ago_s": tenths(now.saturating_duration_since(c.heard_at)),
            "messages": c.messages,
            "last": c.last,
            "subscriber": sub.is_some(),
            "meters": sub.is_some_and(|s| s.0),
            "subscribed_for_s": sub.map(|s| tenths(s.1.saturating_duration_since(now))),
            "held": held,
        })
    }

    /// `osc_client {what, …the sender as listed}` on the desk's push channels.
    fn say(&self, what: &str, to: SocketAddr, c: &Client, now: Instant) {
        let mut v = self.client_json(to, c, now);
        v["what"] = json!(what);
        let text = format!("OSC sender {to} {what}");
        self.console
            .failure_events()
            .put(idn_web::problems::event("osc_client", "info", &text, v));
    }

    /// The sender `to` as listed now, said as `what` (when it is listed).
    fn say_of(&self, what: &str, to: SocketAddr, now: Instant) {
        let c = self.book.lock_ok().clients.get(&to).cloned();
        if let Some(c) = c {
            self.say(what, to, &c, now);
        }
    }

    /// `osc_clients`' answer at `now`.
    fn clients_json(&self, now: Instant) -> Value {
        let (clients, refused) = {
            let b = self.book.lock_ok();
            let clients: Vec<(SocketAddr, Client)> =
                b.clients.iter().map(|(a, c)| (*a, c.clone())).collect();
            (clients, b.refused.clone())
        };
        json!({
            "port": self.port,
            "clients": clients
                .iter()
                .map(|(a, c)| self.client_json(*a, c, now))
                .collect::<Vec<_>>(),
            "refused": refused
                .iter()
                .map(|(ip, r)| json!({
                    "address": ip.to_string(),
                    "last_heard": r.last_heard,
                    "ago_s": tenths(now.saturating_duration_since(r.heard_at)),
                    "messages": r.messages,
                }))
                .collect::<Vec<_>>(),
        })
    }

    /// The state's `osc`.
    fn counts(&self) -> Value {
        let subscribers = self.subscribers.lock_ok().len();
        let clients = self.book.lock_ok().clients.len();
        json!({"port": self.port, "clients": clients, "subscribers": subscribers})
    }

    /// Messages to `to` within its address's budget (`ANSWER_BYTES_PER_S`): answers and
    /// pushes to subscribers alike, so a subscription from a forged address can't make
    /// the desk flood it either. Whether they were sent.
    fn send(&self, to: SocketAddr, msgs: &[Message], now: Instant) -> bool {
        let p = packets(msgs);
        let bytes = p.iter().map(Vec::len).sum();
        if !self.answered.lock_ok().take(to.ip(), bytes, now) {
            return false;
        }
        for p in p {
            let _ = self.socket.send_to(&p, to);
        }
        true
    }

    /// An answer to what `to` sent: within its address's budget, or not sent.
    fn answer(&self, to: SocketAddr, msgs: &[Message]) {
        self.send(to, msgs, Instant::now());
    }

    fn settings(&self) -> Arc<Value> {
        let version = self.console.version();
        let mut c = self.cached.lock_ok();
        if let Some((v, s)) = c.as_ref()
            && *v == version
        {
            return s.clone();
        }
        let s = Arc::new(serde_json::to_value(self.console.settings()).unwrap_or(Value::Null));
        *c = Some((version, s.clone()));
        s
    }

    /// The X32 preamps' values under `addr` (§M.23.1; not in the settings).
    fn preamps(&self, addr: &str) -> Vec<Message> {
        let addr = addr.trim_end_matches('/');
        self.console
            .preamp_osc()
            .into_iter()
            .filter(|(a, _)| a == addr || a.starts_with(&format!("{addr}/")))
            .filter_map(|(a, v)| Some(Message::new(a, vec![arg_of(&v)?])))
            .collect()
    }

    /// One message from `from`.
    fn handle(&self, msg: &Message, from: SocketAddr) {
        match msg.addr.as_str() {
            "/subscribe" => {
                // Only from a sender listened to (as every message, checked where it is
                // received; again here, as subscribing makes the desk send to it unasked).
                if !listened_to(&self.allow, from.ip()) {
                    return;
                }
                let meters = matches!(msg.args.first(), Some(Arg::Str(s)) if s == "meters");
                let mut subs = self.subscribers.lock_ok();
                let fresh = !subs.iter().any(|s| s.to == from);
                if fresh && subs.len() >= MAX_SUBSCRIBERS {
                    return;
                }
                // A new subscriber gets everything, so it starts in step: the desk read
                // with the list held, and listed with it, so the out thread's first
                // changes for it count from what it was sent. A renewal
                // keeps one not taken yet.
                let welcome = if fresh {
                    let pre: Flat = self.console.preamp_osc().into_iter().collect();
                    Some((self.settings(), pre))
                } else {
                    subs.iter_mut()
                        .find(|s| s.to == from)
                        .and_then(|s| s.welcome.take())
                };
                let all = welcome.as_ref().filter(|_| fresh).map(|(s, pre)| {
                    let mut all = query("/", s);
                    for (a, v) in pre {
                        all.extend(arg_of(v).map(|x| Message::new(a.clone(), vec![x])));
                    }
                    all
                });
                subs.retain(|s| s.to != from);
                subs.push(Subscriber {
                    to: from,
                    until: Instant::now() + SUBSCRIPTION,
                    meters,
                    welcome,
                });
                drop(subs);
                if fresh {
                    self.say_of("subscribed", from, Instant::now());
                    self.console.touch();
                }
                if let Some(all) = all
                    && !self.send(from, &all, Instant::now())
                {
                    // Not sent (its address's budget spent): the out thread sends it all,
                    // as changes from nothing, once the budget is back (
                    // it was never sent, only later changes).
                    if let Some(s) = self.subscribers.lock_ok().iter_mut().find(|s| s.to == from) {
                        s.welcome = Some((Arc::new(Value::Null), Flat::new()));
                    }
                }
                return;
            }
            "/unsubscribe" => {
                let was = {
                    let mut subs = self.subscribers.lock_ok();
                    let n = subs.len();
                    subs.retain(|s| s.to != from);
                    subs.len() != n
                };
                if was {
                    self.say_of("unsubscribed", from, Instant::now());
                    self.console.touch();
                }
                return;
            }
            _ => {}
        }
        let settings = self.settings();
        match command_for(msg, &settings) {
            Ok(None) => {
                let mut q = query(&msg.addr, &settings);
                q.extend(self.preamps(&msg.addr));
                self.answer(from, &q)
            }
            Ok(Some((cmd, _))) if cmd.is_empty() => {}
            Ok(Some((cmd, body))) => {
                // Written in the audit as this sender's (§M.25).
                let who = idn_web::Who::osc(from.ip());
                let done = self.console.command_as(&who, &cmd, &body);
                if let Err(e) = done {
                    // The control goes back to where the desk is.
                    let mut back = query(msg.addr.trim_end_matches("/travel"), &settings);
                    back.push(Message::new(
                        "/error",
                        vec![Arg::Str(format!("{}: {e}", msg.addr))],
                    ));
                    self.answer(from, &back);
                }
            }
            Err(e) => self.answer(from, &[Message::new("/error", vec![Arg::Str(e)])]),
        }
    }
}

/// The meters as OSC: each channel's level after its fader (peak dBFS), each desk
/// output's, and the main mix's loudness (momentary, short-term, integrated LUFS).
fn meter_messages(m: &Value) -> Vec<Message> {
    let floats = |key: &str, i: usize| -> Vec<Arg> {
        m[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|v| Arg::Float(v[i].as_f64().unwrap_or(-144.0) as f32))
                    .collect()
            })
            .unwrap_or_default()
    };
    let lufs = m["lufs"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|v| Arg::Float(v.as_f64().unwrap_or(-144.0) as f32))
                .collect()
        })
        .unwrap_or_default();
    vec![
        Message::new("/meters/ch", floats("ch", 2)),
        Message::new("/meters/out", floats("out", 0)),
        Message::new("/meters/lufs", lufs),
    ]
}

/// The out thread: each change, from anywhere, to the subscribers; the meters to those
/// who asked. At most one push of changes each push interval ([`PUSH_EVERY`]); each
/// within the subscriber's address's budget, as answers are ([`Pusher`]).
fn push_loop(sh: &Shared) {
    let every = push_every(idn_common::switches::value("IDN_OSC_PUSH_MS"));
    let mut version = 0;
    let mut pusher = Pusher::default();
    let mut pushed_at: Option<Instant> = None;
    let mut meters_at = Instant::now();
    let mut swept_at: Option<Instant> = None;
    while !sh.stop.load(Ordering::Relaxed) {
        version = sh.console.wait_change(version, Duration::from_millis(100));
        // Subscriptions run out, senders forgotten (§M.38): looked at ten times a second
        // at most.
        if swept_at.is_none_or(|at| at.elapsed() >= Duration::from_millis(100)) {
            let now = Instant::now();
            swept_at = Some(now);
            sh.sweep(now, sh.console.osc_client_keep());
        }
        // A change sooner than the push interval after the last push waits for it, with
        // whatever else changes meanwhile.
        if let Some(at) = pushed_at {
            let wait = every.saturating_sub(at.elapsed());
            if !wait.is_zero() {
                std::thread::sleep(wait);
                version = sh.console.version();
            }
        }
        let subs: Vec<(SocketAddr, bool)> = {
            let mut list = sh.subscribers.lock_ok();
            let now = Instant::now();
            // (One run out since the last sweep is let go, and said, at the next.)
            let on = list.iter_mut().filter(|s| s.until > now);
            // New subscribers: the desk each was sent, for its first changes.
            on.map(|s| {
                if let Some((settings, preamps)) = s.welcome.take() {
                    pusher.welcome(s.to, settings, preamps);
                }
                (s.to, s.meters)
            })
            .collect()
        };
        if subs.is_empty() {
            pusher.clear();
            pushed_at = None;
            continue;
        }
        let to: Vec<SocketAddr> = subs.iter().map(|s| s.0).collect();
        // (The preamps are read each round: an X32's own changes don't move the desk's
        // version. None without an X32.)
        pusher.update(
            &to,
            version,
            || sh.settings(),
            sh.console.preamp_osc().into_iter().collect(),
        );
        let now = Instant::now();
        if pusher.flush(|to, msgs| sh.send(to, msgs, now)) {
            pushed_at = Some(now);
        }
        if meters_at.elapsed() >= Duration::from_millis(100) {
            meters_at = Instant::now();
            if subs.iter().any(|s| s.1) {
                let m = meter_messages(&sh.console.meters());
                for (to, _) in subs.iter().filter(|s| s.1) {
                    sh.send(*to, &m, meters_at);
                }
            }
        }
    }
}

/// OSC control on a UDP port; stopped when dropped.
pub struct Osc {
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
    port: u16,
}

impl Osc {
    /// Listens on `port` (all interfaces; 0: any free one). `allow`: the only senders
    /// listened to (empty: any on this network — loopback, private and link-local
    /// addresses; OSC has no password, so keep it to a trusted network).
    pub fn start(console: Arc<Console>, port: u16, allow: Vec<IpAddr>) -> Result<Osc, String> {
        let socket =
            UdpSocket::bind(("0.0.0.0", port)).map_err(|e| format!("OSC port {port}: {e}"))?;
        socket
            .set_read_timeout(Some(Duration::from_millis(200)))
            .map_err(|e| e.to_string())?;
        let port = socket.local_addr().map_err(|e| e.to_string())?.port();
        let shared = Arc::new(Shared::new(console, socket, port, allow));
        let rx = {
            let sh = shared.clone();
            std::thread::Builder::new()
                .name("idn-mixer-osc".into())
                .spawn(move || {
                    let mut buf = vec![0u8; 65536];
                    while !sh.stop.load(Ordering::Relaxed) {
                        let Ok((n, from)) = sh.socket.recv_from(&mut buf) else {
                            continue;
                        };
                        if !listened_to(&sh.allow, from.ip()) {
                            sh.refused(from.ip(), Instant::now());
                            continue;
                        }
                        match decode(&buf[..n]) {
                            Ok(msgs) => msgs.iter().for_each(|m| {
                                sh.heard(from, Some(m.addr.as_str()), Instant::now());
                                sh.handle(m, from);
                            }),
                            Err(e) => {
                                sh.heard(from, None, Instant::now());
                                sh.answer(from, &[Message::new("/error", vec![Arg::Str(e)])]);
                            }
                        }
                    }
                })
                .map_err(|e| e.to_string())?
        };
        // Each change, from anywhere, to the subscribers; the meters to those who asked.
        let tx = {
            let sh = shared.clone();
            std::thread::Builder::new()
                .name("idn-mixer-osc-out".into())
                .spawn(move || push_loop(&sh))
                .map_err(|e| e.to_string())?
        };
        // Who is on it, for the desk (§M.38).
        shared.console.osc_port().attach(&shared);
        shared.console.touch();
        Ok(Osc {
            shared,
            threads: vec![rx, tx],
            port,
        })
    }

    /// The UDP port it listens on.
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Osc {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        self.shared.console.osc_port().detach(&self.shared);
        self.shared.console.touch();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers to one address are held to its budget; another address has its own, and
    /// the budget comes back with time.
    #[test]
    fn answers_are_rate_limited_per_address() {
        let mut a = Answered::default();
        let t = Instant::now();
        let ip: IpAddr = "192.168.1.20".parse().unwrap();
        let big = ANSWER_BURST as usize;
        assert!(a.take(ip, big, t), "the first answer goes whole");
        assert!(
            !a.take(ip, 100, t),
            "then nothing until the budget comes back"
        );
        assert!(
            a.take("192.168.1.21".parse().unwrap(), 100, t),
            "its own budget"
        );
        assert!(a.take(ip, 100, t + Duration::from_millis(10)));
        // Past the tracked addresses' limit, new ones wait for an old one to be whole.
        for i in 0..MAX_ANSWERED {
            let ip = IpAddr::from([10, 0, (i >> 8) as u8, i as u8]);
            a.take(ip, big, t);
        }
        assert!(!a.take("10.9.9.9".parse().unwrap(), 1, t));
        assert!(a.take("10.9.9.9".parse().unwrap(), 1, t + Duration::from_secs(5)));
    }

    /// The settings are flattened only when the desk's version moved; fast
    /// changes wait together, the newest value of each; a push held back (the address's
    /// budget) is kept, not lost; one who left is let go.
    #[test]
    fn pushes_are_coalesced_and_kept_until_sent() {
        let mut s = crate::desk::Settings::new(4);
        let json = |s: &crate::desk::Settings| Arc::new(serde_json::to_value(s).unwrap());
        let a: SocketAddr = "192.168.1.20:9000".parse().unwrap();
        let b: SocketAddr = "192.168.1.21:9000".parse().unwrap();
        let mut p = Pusher::default();
        // The first round only takes the desk as it is (the subscriber has it all).
        p.update(&[a, b], 1, || json(&s), Flat::new());
        assert!(!p.flush(|_, _| panic!("nothing changed")));
        // The same version: not flattened again.
        p.update(&[a, b], 1, || panic!("flattened again"), Flat::new());
        // Two quick changes to one fader, then one push with the newest.
        s.channels[1].fader = -6.0;
        p.update(&[a, b], 2, || json(&s), Flat::new());
        s.channels[1].fader = -12.0;
        p.update(&[a, b], 3, || json(&s), Flat::new());
        let mut got: Vec<(SocketAddr, Vec<Message>)> = Vec::new();
        // `b`'s budget is spent: its push waits.
        assert!(p.flush(|to, msgs| {
            got.push((to, msgs.to_vec()));
            to == a
        }));
        let to_a = &got.iter().find(|g| g.0 == a).unwrap().1;
        let faders: Vec<&Message> = to_a.iter().filter(|m| m.addr == "/ch/2/fader").collect();
        assert_eq!(faders.len(), 1);
        assert_eq!(faders[0].args, vec![Arg::Float(-12.0)]);
        // Next round: only `b`'s, still there.
        let mut again = Vec::new();
        assert!(p.flush(|to, _| {
            again.push(to);
            true
        }));
        assert_eq!(again, vec![b]);
        assert!(!p.flush(|_, _| panic!("all sent")));
        // A preamp read from an X32 changes; `b` has left.
        p.update(
            &[a],
            3,
            || panic!("flattened again"),
            Flat::from([("/ch/1/preamp/gain".to_owned(), json!(20.0))]),
        );
        let mut to = Vec::new();
        p.flush(|t, msgs| {
            to.push((t, msgs.len()));
            true
        });
        assert_eq!(to, vec![(a, 1)]);
        // No one left: nothing kept.
        p.clear();
        assert!(p.flat.is_none() && p.pending.is_empty());
    }

    /// The first subscriber's first push counts from the desk it was sent when it
    /// subscribed: a mute made before the out thread's first look reaches it (
    /// that look took the desk as it found it, and the mute went to no one).
    #[test]
    fn a_change_just_after_the_first_subscription_is_pushed() {
        let mut s = crate::desk::Settings::new(4);
        let json = |s: &crate::desk::Settings| Arc::new(serde_json::to_value(s).unwrap());
        let a: SocketAddr = "192.168.1.20:9000".parse().unwrap();
        let mut p = Pusher::default();
        // Sent the desk whole as it subscribes; then channel 4 muted.
        let sent = json(&s);
        let gain = |g: f64| Flat::from([("/ch/1/preamp/gain".to_owned(), json!(g))]);
        s.channels[3].mute = true;
        p.welcome(a, sent, gain(10.0));
        p.update(&[a], 2, || json(&s), gain(20.0));
        let mut got: Vec<Message> = Vec::new();
        assert!(p.flush(|_, msgs| {
            got.extend_from_slice(msgs);
            true
        }));
        assert!(got.iter().any(|m| m.addr == "/ch/4/mute"), "{got:?}");
        assert!(got.iter().any(|m| m.addr == "/ch/1/preamp/gain"), "{got:?}");
        assert!(!got.iter().any(|m| m.addr == "/ch/3/mute"), "{got:?}");
        // Nothing else changed: nothing more.
        p.update(&[a], 2, || panic!("flattened again"), gain(20.0));
        assert!(!p.flush(|_, _| panic!("nothing changed")));
    }

    /// A new subscriber its address's budget kept the desk from (welcomed with nothing
    /// sent) is pushed the desk whole, kept until it goes (it was never
    /// sent, the values that don't change left at its defaults).
    #[test]
    fn a_desk_not_sent_on_subscribing_is_pushed_whole() {
        let s = crate::desk::Settings::new(4);
        let json = |s: &crate::desk::Settings| Arc::new(serde_json::to_value(s).unwrap());
        let a: SocketAddr = "192.168.1.20:9000".parse().unwrap();
        let mut p = Pusher::default();
        p.welcome(a, Arc::new(Value::Null), Flat::new());
        p.update(&[a], 1, || json(&s), Flat::new());
        // The budget still spent: kept.
        assert!(!p.flush(|_, _| false));
        let mut got: Vec<Message> = Vec::new();
        assert!(p.flush(|_, msgs| {
            got.extend_from_slice(msgs);
            true
        }));
        assert!(got.iter().any(|m| m.addr == "/ch/4/fader"), "{got:?}");
        assert!(got.iter().any(|m| m.addr == "/ch/3/mute"), "{got:?}");
    }

    #[test]
    fn the_push_interval_is_a_setting() {
        assert_eq!(push_every(None), PUSH_EVERY);
        assert_eq!(push_every(Some("20".into())), Duration::from_millis(20));
        assert_eq!(push_every(Some("0".into())), Duration::from_millis(10));
        assert_eq!(push_every(Some("junk".into())), PUSH_EVERY);
    }

    /// A subscription is taken only from a sender the desk listens to: the allow list,
    /// else this network.
    #[test]
    fn who_is_listened_to() {
        let lan: IpAddr = "192.168.1.20".parse().unwrap();
        let far: IpAddr = "8.8.8.8".parse().unwrap();
        assert!(listened_to(&[], lan) && !listened_to(&[], far));
        assert!(listened_to(&[far], far) && !listened_to(&[far], lan));
    }

    #[test]
    fn addresses_become_patches() {
        let s = serde_json::to_value(crate::desk::Settings::new(8)).unwrap();
        let cmd = |addr: &str, a: Arg| {
            command_for(&Message::new(addr, vec![a]), &s)
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            cmd("/ch/3/fader", Arg::Float(-6.0)),
            ("channel".into(), json!({"n": 3, "fader": -6.0}))
        );
        // An on/off setting from a float (a TouchOSC button) and from T/F.
        assert_eq!(
            cmd("/ch/1/mute", Arg::Float(1.0)).1,
            json!({"n": 1, "mute": true})
        );
        assert_eq!(
            cmd("/aux/2/mute", Arg::Bool(false)).1,
            json!({"bus": 2, "mute": false})
        );
        // Inside arrays, from 1: the others kept (null).
        assert_eq!(
            cmd("/ch/5/eq/2/gain", Arg::Int(3)).1,
            json!({"n": 5, "eq": [null, {"gain": 3.0}]})
        );
        assert_eq!(
            cmd("/ch/5/sends/2/level/travel", Arg::Float(1.0)).1,
            json!({"n": 5, "sends": [null, {"level": 10.0}]})
        );
        assert_eq!(
            cmd("/main/fader/travel", Arg::Float(0.0)).1["fader"],
            json!(-144.0)
        );
        assert_eq!(
            cmd("/mutegroup/2/on", Arg::Int(1)),
            ("mute_group".into(), json!({"group": 2, "on": true}))
        );
        assert_eq!(cmd("/fx/1/effect/size", Arg::Float(0.5)).0, "fx");
        assert_eq!(
            cmd("/desk/automix", Arg::Int(1)),
            ("desk".into(), json!({"automix": true}))
        );
        assert_eq!(
            cmd("/ch/2/name", Arg::Str("Pastor".into())).1,
            json!({"n": 2, "name": "Pastor"})
        );
        assert_eq!(
            cmd("/snapshot/recall", Arg::Str("Sunday".into())),
            ("snapshot_recall".into(), json!({"name": "Sunday"}))
        );
        assert_eq!(
            cmd("/cmd", Arg::Str("clear_solo".into())),
            ("clear_solo".into(), json!({}))
        );
        // A query, and what is refused.
        assert_eq!(
            command_for(&Message::new("/ch/3/fader", vec![]), &s).unwrap(),
            None
        );
        let err = |addr: &str| command_for(&Message::new(addr, vec![Arg::Int(1)]), &s).is_err();
        assert!(err("/ch/0/fader") && err("/nothing") && err("/ch/1/inserts") && err("/ch/1/eq"));
        assert!(err("/ch/1/mute/travel") && err("/desk/channels"));
        // `/cmd`: an operator's commands only.
        let cmd_err =
            |c: &str| command_for(&Message::new("/cmd", vec![Arg::Str(c.into())]), &s).is_err();
        for c in [
            "restart",
            "lock",
            "route",
            "receiver_latency",
            "snapshot_delete",
            "endpoint_add",
            "endpoint_remove",
            "plugins_scan",
            "plugin_set",
            "insert",
            "channel_count",
            "output",
            "desk",
            "starter",
            "",
        ] {
            assert!(cmd_err(c), "{c}");
        }
        for c in [
            "channel",
            "snapshot_recall",
            "snapshot_save",
            "record_start",
            "record_stop",
            "record_marker",
            "send",
        ] {
            assert!(!cmd_err(c), "{c}");
        }
        // A strip's patch never reaches its plugin inserts.
        let with = |c: &str, b: &str| {
            command_for(
                &Message::new("/cmd", vec![Arg::Str(c.into()), Arg::Str(b.into())]),
                &s,
            )
        };
        assert!(with("bus", r#"{"bus":"main","inserts":[]}"#).is_err());
        assert!(with("channels", r#"[{"n":1,"insert_point":"post"}]"#).is_err());
        assert!(with("channel", r#"{"n":1,"fader_db":-3}"#).is_ok());
        assert!(err("/ch/1/insert_point"));
        // The query's replies: everything under the address, faders with their travel.
        let q = query("/ch/3/fader", &s);
        assert_eq!(q.len(), 2);
        assert_eq!(q[1].addr, "/ch/3/fader/travel");
        assert!(query("/ch/3", &s).len() > 50);
    }

    #[test]
    fn a_tablet_moves_a_fader_and_hears_of_changes() {
        let cfg = crate::engine::ConsoleConfig {
            name: "OSC test".into(),
            channels: 8,
            mdns: Some(false),
            ..Default::default()
        };
        let console = Arc::new(Console::start(cfg).unwrap());
        let osc = Osc::start(console.clone(), 0, vec![]).unwrap();
        let tablet = UdpSocket::bind("127.0.0.1:0").unwrap();
        tablet
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let to = ("127.0.0.1", osc.port());
        let send = |m: Message| tablet.send_to(&encode(&m), to).unwrap();
        let recv_all = || {
            let mut got = Vec::new();
            let mut buf = vec![0u8; 65536];
            while let Ok((n, _)) = tablet.recv_from(&mut buf) {
                got.extend(decode(&buf[..n]).unwrap());
            }
            got
        };
        // Subscribing brings everything.
        send(Message::new("/subscribe", vec![]));
        let all = recv_all();
        assert!(all.iter().any(|m| m.addr == "/ch/8/fader"), "{}", all.len());
        // A fader moved by OSC changes the desk.
        send(Message::new("/ch/2/fader", vec![Arg::Float(-12.0)]));
        let back = recv_all();
        assert_eq!(console.settings().channels[1].fader, -12.0);
        assert!(
            back.iter()
                .any(|m| m.addr == "/ch/2/fader" && m.args == vec![Arg::Float(-12.0)])
        );
        // A change made elsewhere (the panel) reaches the subscriber.
        console.channel(4, &json!({"mute": true})).unwrap();
        let back = recv_all();
        assert!(
            back.iter()
                .any(|m| m.addr == "/ch/4/mute" && m.args == vec![Arg::Int(1)]),
            "{back:?}"
        );
        // A query.
        send(Message::new("/ch/2/fader", vec![]));
        let q = recv_all();
        assert!(q.iter().any(|m| m.addr == "/ch/2/fader/travel"));
        // Locked: refused, and the control sent back to where the desk is.
        console.lock(true);
        send(Message::new("/ch/2/fader", vec![Arg::Float(0.0)]));
        let back = recv_all();
        assert_eq!(console.settings().channels[1].fader, -12.0);
        assert!(back.iter().any(|m| m.addr == "/error"));
        assert!(
            back.iter()
                .any(|m| m.addr == "/ch/2/fader" && m.args == vec![Arg::Float(-12.0)])
        );
        console.lock(false);
        // Both written in the desk's audit as this sender's (§M.25).
        let log = console.audit().newest(20);
        let osc_lines: Vec<&Value> = log
            .iter()
            .filter(|l| l["user"] == "osc 127.0.0.1")
            .collect();
        assert!(osc_lines.iter().any(|l| l["ok"] == true), "{log:?}");
        assert!(
            osc_lines
                .iter()
                .any(|l| l["ok"] == false && l["error"] == "the desk is locked"),
            "{log:?}"
        );
        // Meters for those who ask.
        send(Message::new("/subscribe", vec![Arg::Str("meters".into())]));
        let mut buf = vec![0u8; 65536];
        let deadline = Instant::now() + Duration::from_secs(3);
        let ch = loop {
            assert!(Instant::now() < deadline, "no meters");
            let (n, _) = tablet.recv_from(&mut buf).unwrap();
            if let Some(m) = decode(&buf[..n])
                .unwrap()
                .into_iter()
                .find(|m| m.addr == "/meters/ch")
            {
                break m;
            }
        };
        assert_eq!(ch.args.len(), 8);
        drop(osc);
    }

    /// The `osc_client` events said on the desk, oldest first: (what, address, port).
    fn client_events(console: &Console) -> Vec<(String, String, u64)> {
        let mut all = console.failure_events().newest(500);
        all.reverse();
        all.iter()
            .filter(|e| e["event"] == "osc_client")
            .map(|e| {
                (
                    e["what"].as_str().unwrap_or("").to_owned(),
                    e["address"].as_str().unwrap_or("").to_owned(),
                    e["port"].as_u64().unwrap_or(0),
                )
            })
            .collect()
    }

    /// Who is on the port (§M.38): a sender listed with its last address and its count,
    /// a subscriber with its meters and what is left of its subscription, a sender
    /// forgotten the keep time after its last message; each come, gone, subscribed and
    /// unsubscribed said, and the state's counts moved with them. With OSC off, nothing;
    /// a sender not on the allow list is among the refused, not the clients.
    #[test]
    fn who_is_on_the_port() {
        let cfg = crate::engine::ConsoleConfig {
            name: "OSC clients test".into(),
            channels: 4,
            mdns: Some(false),
            ..Default::default()
        };
        let console = Arc::new(Console::start(cfg).unwrap());
        let off = json!({"port": null, "clients": [], "refused": []});
        assert_eq!(console.osc_clients(), off);
        assert_eq!(
            console.state()["osc"],
            json!({"port": null, "clients": 0, "subscribers": 0})
        );
        // The keep time is a desk setting, 10 s to a day.
        assert!(
            console
                .desk(&json!({"osc_client_keep_s": 5}))
                .unwrap_err()
                .starts_with("osc_client_keep_s:")
        );
        console.desk(&json!({"osc_client_keep_s": 60})).unwrap();
        let keep = console.osc_client_keep();
        assert_eq!(keep, Duration::from_secs(60));
        let osc = Osc::start(console.clone(), 0, vec![]).unwrap();
        let tablet = UdpSocket::bind("127.0.0.1:0").unwrap();
        let me = tablet.local_addr().unwrap();
        let to = ("127.0.0.1", osc.port());
        let send = |m: Message| tablet.send_to(&encode(&m), to).unwrap();
        let until = |what: &str, ok: &dyn Fn(&Value) -> bool| -> Value {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let l = console.osc_clients();
                if ok(&l) {
                    return l;
                }
                assert!(Instant::now() < deadline, "{what}: {l}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let counts = |clients: u64, subscribers: u64| json!({"port": osc.port(), "clients": clients, "subscribers": subscribers});
        assert_eq!(console.state()["osc"], counts(0, 0));
        // Two queries: listed once, with the last one's address and both counted.
        let v0 = console.version();
        send(Message::new("/ch/1/mute", vec![]));
        send(Message::new("/ch/2/fader", vec![]));
        let l = until("two messages", &|l: &Value| {
            l["clients"][0]["messages"] == 2
        });
        assert_eq!(l["port"], osc.port());
        assert_eq!(l["clients"].as_array().unwrap().len(), 1, "{l}");
        let c = &l["clients"][0];
        assert_eq!(c["address"], "127.0.0.1");
        assert_eq!(c["port"], me.port());
        assert_eq!(c["last"], "/ch/2/fader");
        assert_eq!(c["subscriber"], false);
        assert_eq!(c["meters"], false);
        assert_eq!(c["subscribed_for_s"], Value::Null);
        assert_eq!(c["held"], false);
        assert!(c["first_heard"].as_u64().unwrap() <= c["last_heard"].as_u64().unwrap());
        assert!(c["ago_s"].as_f64().unwrap() >= 0.0);
        assert!(console.version() > v0, "a sender come moves the state");
        assert_eq!(console.state()["osc"], counts(1, 0));
        // A subscriber, with the meters.
        send(Message::new("/subscribe", vec![Arg::Str("meters".into())]));
        let l = until("subscribed", &|l: &Value| {
            l["clients"][0]["subscriber"] == true
        });
        let c = &l["clients"][0];
        assert_eq!(c["meters"], true);
        assert_eq!(c["last"], "/subscribe");
        let left = c["subscribed_for_s"].as_f64().unwrap();
        assert!(left > 0.0 && left <= SUBSCRIPTION.as_secs_f64(), "{left}");
        assert_eq!(console.state()["osc"], counts(1, 1));
        // Unsubscribed: still a sender.
        send(Message::new("/unsubscribe", vec![]));
        let l = until("unsubscribed", &|l: &Value| {
            l["clients"][0]["subscriber"] == false
        });
        assert_eq!(l["clients"][0]["messages"], 4);
        assert_eq!(l["clients"][0]["last"], "/unsubscribe");
        assert_eq!(console.state()["osc"], counts(1, 0));
        // Not forgotten before the keep time after its last message; forgotten then.
        osc.shared
            .sweep(Instant::now() + keep - Duration::from_secs(5), keep);
        assert_eq!(
            console.osc_clients()["clients"].as_array().unwrap().len(),
            1
        );
        osc.shared.sweep(Instant::now() + keep, keep);
        assert_eq!(console.osc_clients()["clients"], json!([]));
        assert_eq!(console.state()["osc"], counts(0, 0));
        let said: Vec<(String, String, u64)> = ["joined", "subscribed", "unsubscribed", "left"]
            .iter()
            .map(|w| {
                (
                    (*w).to_owned(),
                    "127.0.0.1".to_owned(),
                    u64::from(me.port()),
                )
            })
            .collect();
        assert_eq!(client_events(&console), said);
        // Stopped: nothing.
        drop(osc);
        assert_eq!(console.osc_clients(), off);
        assert_eq!(console.state()["osc"]["port"], Value::Null);
        // A sender not on the allow list: refused, not a client, and nothing changed.
        let osc = Osc::start(console.clone(), 0, vec!["10.9.9.9".parse().unwrap()]).unwrap();
        let to = ("127.0.0.1", osc.port());
        for _ in 0..2 {
            let m = Message::new("/ch/1/mute", vec![Arg::Int(1)]);
            tablet.send_to(&encode(&m), to).unwrap();
        }
        let l = until("refused", &|l: &Value| l["refused"][0]["messages"] == 2);
        assert_eq!(l["refused"][0]["address"], "127.0.0.1");
        assert!(l["refused"][0]["last_heard"].as_u64().unwrap() > 0);
        assert_eq!(l["clients"], json!([]));
        assert!(!console.settings().channels[0].mute);
        drop(osc);
    }

    /// At most 64 senders: a new one forgets the one heard longest ago that isn't
    /// subscribing. A sender is forgotten the keep time after its last message unless it
    /// subscribes; a subscription not renewed ends (`unsubscribed`), and with nothing
    /// heard for the keep time the sender goes too (`left`). The refused: the 16 heard
    /// last, the newest first.
    #[test]
    fn senders_are_forgotten_oldest_first_and_after_the_keep_time() {
        let cfg = crate::engine::ConsoleConfig {
            name: "OSC book test".into(),
            channels: 4,
            mdns: Some(false),
            ..Default::default()
        };
        let console = Arc::new(Console::start(cfg).unwrap());
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sh = Shared::new(console.clone(), socket, 0, vec![]);
        let t = Instant::now();
        let at = |i: u8| SocketAddr::from(([192, 168, 7, i], 9000));
        let ms = |n: u64| Duration::from_millis(n);
        let keep = Duration::from_secs(60);
        let listed = |a: SocketAddr| sh.book.lock_ok().clients.contains_key(&a);
        // The first heard subscribes.
        sh.heard(at(0), Some("/subscribe"), t);
        sh.subscribers.lock_ok().push(Subscriber {
            to: at(0),
            until: t + keep * 2,
            meters: false,
            welcome: None,
        });
        for i in 1..64u8 {
            sh.heard(at(i), Some("/ch/1/fader"), t + ms(u64::from(i)));
        }
        assert_eq!(sh.counts()["clients"], 64);
        assert_eq!(sh.counts()["subscribers"], 1);
        // One more: the one heard longest ago that isn't subscribing goes for it.
        sh.heard(at(64), Some("/ch/2/mute"), t + ms(100));
        assert_eq!(sh.counts()["clients"], 64);
        assert!(listed(at(0)) && !listed(at(1)) && listed(at(2)) && listed(at(64)));
        // Heard again: counted, not listed twice.
        sh.heard(at(64), Some("/ch/3/mute"), t + ms(200));
        let c = sh.book.lock_ok().clients[&at(64)].clone();
        assert_eq!((c.messages, c.last.as_str()), (2, "/ch/3/mute"));
        // Not yet the keep time after anyone's last message: all kept.
        sh.sweep(t + keep - Duration::from_secs(1), keep);
        assert_eq!(sh.counts()["clients"], 64);
        // The keep time after the last one's: all forgotten but the subscriber.
        sh.sweep(t + keep + ms(200), keep);
        assert_eq!(sh.counts()["clients"], 1);
        assert!(listed(at(0)));
        // Its subscription not renewed, nothing heard for the keep time: it goes too.
        sh.sweep(t + keep * 2, keep);
        assert_eq!(
            sh.counts(),
            json!({"port": 0, "clients": 0, "subscribers": 0})
        );
        let said = client_events(&console);
        let what = |w: &str| said.iter().filter(|e| e.0 == w).count();
        assert_eq!((what("joined"), what("left")), (65, 65));
        assert_eq!(said[64].0, "left");
        assert_eq!(said[64].1, "192.168.7.1");
        let n = said.len();
        assert_eq!(said[n - 2].0, "unsubscribed");
        assert_eq!(said[n - 1].0, "left");
        assert_eq!(said[n - 1].1, "192.168.7.0");
        // The refused: the 16 heard last, the newest first, each counted.
        for i in 0..20u8 {
            sh.refused(IpAddr::from([8, 8, 8, i]), t);
        }
        sh.refused(IpAddr::from([8, 8, 8, 5]), t + ms(10));
        let l = sh.clients_json(t + Duration::from_secs(2));
        let refused = l["refused"].as_array().unwrap();
        assert_eq!(refused.len(), MAX_REFUSED);
        assert_eq!(refused[0]["address"], "8.8.8.5");
        assert_eq!(refused[0]["messages"], 2);
        assert_eq!(refused[0]["ago_s"], 2.0);
        assert_eq!(refused[1]["address"], "8.8.8.19");
        assert!(!refused.iter().any(|r| r["address"] == "8.8.8.3"));
        assert_eq!(l["clients"], json!([]));
    }
}
