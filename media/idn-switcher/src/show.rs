//! The show: a cue list, run of show (spec/extensions/idn-switcher.md §S.27, G1). Each cue
//! fires its actions together on one Go — the switcher's own commands, a desk's snapshot, a
//! web request (a presentation program's API, a Companion button), an OSC message — and
//! may follow on by itself after a time. A Planning Center service plan can become a
//! show (with the user's own personal access token).
//!
//! No I/O but [`run_external`] (a mixer, HTTP, OSC) and [`Pco`] (Planning Center); the
//! switcher's own commands are run by the program that owns the switcher.

use crate::address::hide_password;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// The desk's change header (a mixer action's HTTP recall).
const DESK_HEADER: &str = idn_web::guard::DESK.header;

/// Something a cue does.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// A switcher command (the API's, `POST /api/v1/<command>`) and its body; `input`
    /// and `camera` may name an input by its label (found when the cue fires).
    Switcher { command: String, body: Value },
    /// A mixing desk's snapshot. `desk`: the desk's source name ("HOST (Mixer)"), over IDN
    /// (the switcher's connection to it; the desk takes it from devices of its site,
    /// idn-mixer §M.21). Else `url`: `http://host:29214` (its API) or `osc://host:port`
    /// (its OSC control, §M.16), for a desk that isn't in a site.
    Mixer {
        desk: String,
        url: String,
        snapshot: String,
    },
    /// A web request: `method`, `url`, a JSON or text `body` (empty: none).
    Http {
        method: String,
        url: String,
        body: String,
    },
    /// An OSC message to `to` (`host:port`), with its arguments (numbers, strings, true
    /// and false).
    Osc {
        to: String,
        path: String,
        args: Vec<Value>,
    },
}

impl Action {
    pub fn to_json(&self) -> Value {
        match self {
            Action::Switcher { command, body } => {
                json!({"do": "switcher", "command": command, "body": body})
            }
            Action::Mixer {
                desk,
                url,
                snapshot,
            } if desk.is_empty() => {
                json!({"do": "mixer", "url": url, "snapshot": snapshot})
            }
            Action::Mixer { desk, snapshot, .. } => {
                json!({"do": "mixer", "desk": desk, "snapshot": snapshot})
            }
            Action::Http { method, url, body } => {
                json!({"do": "http", "method": method, "url": url, "body": body})
            }
            Action::Osc { to, path, args } => {
                json!({"do": "osc", "to": to, "path": path, "args": args})
            }
        }
    }

    pub fn from_json(v: &Value) -> Result<Action, String> {
        let s = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        let need = |k: &str| -> Result<String, String> {
            Some(s(k))
                .filter(|x| !x.is_empty())
                .ok_or(format!("a {} action needs {k}", s("do")))
        };
        Ok(match v["do"].as_str().unwrap_or("") {
            "switcher" => Action::Switcher {
                command: need("command").and_then(|c| cue_may_run(&c).map(|_| c))?,
                body: if v["body"].is_object() {
                    v["body"].clone()
                } else {
                    json!({})
                },
            },
            "mixer" => Action::Mixer {
                desk: s("desk"),
                url: if s("desk").is_empty() {
                    let url =
                        need("url").map_err(|_| "a mixer action needs desk (or url)".to_owned())?;
                    desk_address(&url)?;
                    url
                } else {
                    String::new()
                },
                snapshot: need("snapshot")?,
            },
            "http" => {
                let method = Some(s("method").to_uppercase())
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| "POST".into());
                // A token only: it goes into the request line as it is (a space or a line
                // break in it made a request of its own).
                if !method
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c))
                {
                    return Err("an http action's method: a word such as GET or POST".into());
                }
                Action::Http {
                    method,
                    url: need("url")?,
                    body: s("body"),
                }
            }
            "osc" => {
                let path = need("path")?;
                if !path.starts_with('/') {
                    return Err("an OSC path starts with /".into());
                }
                Action::Osc {
                    to: need("to")?,
                    path,
                    args: v["args"].as_array().cloned().unwrap_or_default(),
                }
            }
            other => {
                return Err(format!("no action {other:?}: switcher, mixer, http or osc"));
            }
        })
    }
}

/// One cue.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Cue {
    pub name: String,
    pub notes: String,
    /// What it is, as the plan says: `item`, `song`, `media`, or `header` (a heading in
    /// the list: Go passes over it).
    pub kind: String,
    /// Its planned length, seconds.
    pub length: Option<f64>,
    /// Goes on to the next cue by itself this long after it fired, seconds (only then:
    /// [`Runner::follow_due`]).
    pub follow: Option<f64>,
    pub actions: Vec<Action>,
}

impl Cue {
    pub fn header(&self) -> bool {
        self.kind == "header"
    }

    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name, "notes": self.notes, "kind": self.kind,
            "length": self.length, "follow": self.follow,
            "actions": self.actions.iter().map(Action::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(v: &Value) -> Result<Cue, String> {
        // At most a day: a follow of 1e300 s panicked the show thread when it became a
        // Duration.
        let secs = |k: &str| {
            v[k].as_f64()
                .filter(|s| *s > 0.0 && s.is_finite())
                .map(|s| s.min(86_400.0))
        };
        Ok(Cue {
            name: v["name"].as_str().unwrap_or("").to_owned(),
            notes: v["notes"].as_str().unwrap_or("").to_owned(),
            kind: v["kind"]
                .as_str()
                .filter(|k| !k.is_empty())
                .unwrap_or("item")
                .to_owned(),
            length: secs("length"),
            follow: secs("follow"),
            actions: v["actions"]
                .as_array()
                .map(|a| a.iter().map(Action::from_json).collect::<Result<_, _>>())
                .transpose()?
                .unwrap_or_default(),
        })
    }
}

/// A show: its cues in order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Show {
    pub name: String,
    /// Where it came from (`Planning Center: Sunday 9:00, 2026-11-01`), if imported.
    pub source: String,
    pub cues: Vec<Cue>,
}

/// At most this many cues in a show.
pub const MAX_CUES: usize = 1000;

impl Show {
    pub fn to_json(&self) -> Value {
        json!({"name": self.name, "source": self.source,
               "cues": self.cues.iter().map(Cue::to_json).collect::<Vec<_>>()})
    }

    /// The show's version: a hash of its content (what `show_set`'s and the cue edits'
    /// `if_version` is checked against), at most 2^53 (exact in JavaScript).
    pub fn version(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in self.to_json().to_string().bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h & ((1 << 53) - 1)
    }

    /// A saved show read back: an action this build can't read (an older build's file
    /// with a newer action, a check added since) is left out of its cue and named in the
    /// notes, rather than the whole show lost.
    pub fn from_saved(v: &Value) -> (Show, Vec<String>) {
        match Show::from_saved_or_err(v) {
            Ok(r) => r,
            Err((e, mut notes)) => {
                notes.push(e);
                (Show::default(), notes)
            }
        }
    }

    /// [`from_saved`](Self::from_saved), but a show that can't be read even without
    /// those actions is an error (with the notes so far), not an empty show: for loading
    /// one by name (`show_load`), which then says why.
    pub fn from_saved_or_err(v: &Value) -> Result<(Show, Vec<String>), (String, Vec<String>)> {
        let mut notes = Vec::new();
        let mut v = v.clone();
        if let Some(cues) = v["cues"].as_array_mut() {
            for (k, c) in cues.iter_mut().enumerate() {
                if let Some(acts) = c["actions"].as_array() {
                    let kept: Vec<Value> = acts
                        .iter()
                        .filter(|a| match Action::from_json(a) {
                            Ok(_) => true,
                            Err(e) => {
                                notes.push(format!("cue {}: {e}", k + 1));
                                false
                            }
                        })
                        .cloned()
                        .collect();
                    c["actions"] = Value::Array(kept);
                }
            }
            cues.truncate(MAX_CUES);
        }
        match Show::from_json(&v) {
            Ok(s) => Ok((s, notes)),
            Err(e) => Err((e, notes)),
        }
    }

    pub fn from_json(v: &Value) -> Result<Show, String> {
        let cues: Vec<Cue> = v["cues"]
            .as_array()
            .map(|a| {
                a.iter()
                    .enumerate()
                    .map(|(k, c)| Cue::from_json(c).map_err(|e| format!("cue {}: {e}", k + 1)))
                    .collect::<Result<_, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        if cues.len() > MAX_CUES {
            return Err(format!("at most {MAX_CUES} cues"));
        }
        Ok(Show {
            name: v["name"].as_str().unwrap_or("").to_owned(),
            source: v["source"].as_str().unwrap_or("").to_owned(),
            cues,
        })
    }
}

/// Where a show is: the cue last fired and the one Go fires next (standby).
#[derive(Debug, Clone, Default)]
pub struct Runner {
    /// The show: replaced, rearranged and renamed by the calls here, which keep
    /// [`version`](Self::version) right.
    pub show: Show,
    /// The cue last fired, and when.
    pub current: Option<(usize, Instant)>,
    /// The cue Go fires (`None`: the end).
    pub next: Option<usize>,
    /// The current cue's follow time passed with nothing to go on to, or was past already as
    /// it was set: it fires nothing more until the cue fires again.
    follow_spent: bool,
    /// The show's version, once asked for.
    version: Option<u64>,
}

impl Runner {
    /// A show at its start (standing by on its first cue that isn't a header).
    pub fn new(show: Show) -> Runner {
        let next = Self::playable_from(&show, 0);
        Runner {
            show,
            current: None,
            next,
            follow_spent: false,
            version: None,
        }
    }

    /// [`Show::version`] of the show here, worked out once for each edit (every look at the
    /// state asks for it).
    pub fn version(&mut self) -> u64 {
        *self.version.get_or_insert_with(|| self.show.version())
    }

    /// The show called `name` from now on.
    pub fn rename(&mut self, name: String) {
        self.show.name = name;
        self.version = None;
    }

    fn playable_from(show: &Show, k: usize) -> Option<usize> {
        (k..show.cues.len()).find(|&i| !show.cues[i].header())
    }

    /// Fires the next cue: its index (`None`: nothing left). The one after stands by.
    pub fn go(&mut self) -> Option<usize> {
        let k = self.next?;
        self.fire(k);
        Some(k)
    }

    /// Fires cue `k` (its actions are the caller's to run) and stands by on the one after.
    pub fn fire(&mut self, k: usize) {
        self.current = Some((k, Instant::now()));
        self.follow_spent = false;
        self.next = Self::playable_from(&self.show, k + 1);
    }

    /// Fires the cue before the one last fired (to put back what it set): its index.
    pub fn back(&mut self) -> Option<usize> {
        let (cur, _) = self.current?;
        let k = (0..cur).rev().find(|&i| !self.show.cues[i].header())?;
        self.fire(k);
        Some(k)
    }

    /// Stands by on cue `k` (nothing fires: a follow time that has passed is spent; one still
    /// ahead goes on to this cue).
    pub fn standby(&mut self, k: usize) -> Result<(), String> {
        if k >= self.show.cues.len() {
            return Err(format!("cues are 1 to {}", self.show.cues.len()));
        }
        self.follow_spent |= self.follow_passed();
        self.next = Self::playable_from(&self.show, k);
        Ok(())
    }

    /// The show changed (edited, imported again): keeps the places as far as they still
    /// exist.
    pub fn replace(&mut self, show: Show) {
        let n = show.cues.len();
        let (follow, spent) = self.follow_before_edit();
        self.show = show;
        self.version = None;
        self.current = self.current.filter(|(k, _)| *k < n);
        self.follow_after_edit(follow, spent);
        self.next = match self.next {
            Some(k) if k < n => Self::playable_from(&self.show, k),
            _ if self.current.is_none() => Self::playable_from(&self.show, 0),
            _ => None,
        };
    }

    /// The show's cues added to, removed or moved: `old_of_new[i]` is where cue `i` of
    /// `show` was before (`None`: a new one). The current cue stays the same cue; the
    /// next one too, or (removed) the cue that took its place. At the show's end (a
    /// current cue, no next) a cue added after the current one is next; the current one
    /// removed there leaves no next (not cue 1).
    pub fn rearrange(&mut self, show: Show, old_of_new: &[Option<usize>]) {
        let new_of = |k: usize| old_of_new.iter().position(|o| *o == Some(k));
        // Where old cue `k` was, gone: the cues before it that are still there (new ones
        // before it too).
        let in_place_of = |k: usize| {
            old_of_new
                .iter()
                .take_while(|o| o.is_none_or(|o| o < k))
                .count()
        };
        let was = self.current;
        let (follow, spent) = self.follow_before_edit();
        self.current = self.current.and_then(|(k, at)| new_of(k).map(|j| (j, at)));
        self.next = match (self.next, was) {
            (Some(k), _) => Self::playable_from(&show, new_of(k).unwrap_or_else(|| in_place_of(k))),
            (None, None) => Self::playable_from(&show, 0),
            (None, Some((k, _))) => {
                let after = new_of(k).map_or_else(|| in_place_of(k), |j| j + 1);
                Self::playable_from(&show, after)
            }
        };
        self.show = show;
        self.version = None;
        self.follow_after_edit(follow, spent);
    }

    /// The current cue's follow time has passed: Go now. Good for that one moment: with no
    /// next cue as it passes it is spent, and a cue made the next one later (stood by on,
    /// added) doesn't fire by itself.
    pub fn follow_due(&self) -> bool {
        self.next.is_some() && !self.follow_spent && self.follow_passed()
    }

    /// The current cue's follow time, if it has one.
    fn follow(&self) -> Option<f64> {
        let (k, _) = self.current?;
        self.show.cues.get(k)?.follow
    }

    /// Whether the current cue has a follow time and it has passed.
    fn follow_passed(&self) -> bool {
        self.current.zip(self.follow()).is_some_and(|((_, at), f)| {
            Duration::try_from_secs_f64(f).is_ok_and(|d| at.elapsed() >= d)
        })
    }

    /// Before an edit of the cues: the current cue's follow time, and whether it is spent
    /// (one that has only just passed, its next cue not fired yet, isn't).
    fn follow_before_edit(&self) -> (Option<f64>, bool) {
        let passed = self.next.is_none() && self.follow_passed();
        (self.follow(), self.follow_spent || passed)
    }

    /// After an edit of the cues, with what [`follow_before_edit`](Self::follow_before_edit)
    /// gave: another follow time counts if it is still ahead, and is spent if past already.
    fn follow_after_edit(&mut self, was: Option<f64>, spent: bool) {
        self.follow_spent = if self.follow() == was {
            spent
        } else {
            self.follow_passed()
        };
    }

    /// For the state: the places, and how long the current cue has run.
    pub fn status(&self) -> Value {
        json!({
            "current": self.current.map(|(k, _)| k + 1),
            "elapsed": self.current.map(|(_, at)| (at.elapsed().as_secs_f64() * 10.0).round() / 10.0),
            "next": self.next.map(|k| k + 1),
        })
    }
}

/// The command that answers an address with its secrets.
pub(crate) const ADDRESS_WHOLE: &str = "address_whole";

/// The commands that change where the switcher connects, and the credentials it keeps:
/// saved stream destinations (their stream keys); the Planning Center token; and the one
/// that answers a masked address whole.
pub const ADMIN_COMMANDS: &[&str] = &crate::service::ADMIN_NAMES;

/// Whether a cue's switcher action may run `command`: one there is, not the show's own
/// (`cue_*`, `show_*`), Planning Center's, nor an administrator's ([`ADMIN_COMMANDS`]: a
/// show is saved data, and loading one must not change where the switcher connects, nor
/// firing one bring out a stream key). The command table says which.
pub fn cue_may_run(command: &str) -> Result<(), String> {
    // (One there isn't was taken, and failed only as its cue fired.)
    if !crate::service::is_command(command) {
        return Err(format!("no command {command:?}"));
    }
    if crate::service::barred_from_cues(command) {
        return Err(format!(
            "a cue can't run {command} (the show's own or an administrator's command)"
        ));
    }
    Ok(())
}

/// Runs a mixer (by `url`), web or OSC action (the switcher's own, and a desk's by name,
/// are the caller's: [`crate::Switcher::desk_snapshot`]). `local`: a web or OSC action may
/// go to this machine ([`crate::SwitcherConfig::local_cue_web`]). An error has the action's
/// address without its secrets.
pub fn run_external(a: &Action, local: bool) -> Result<(), String> {
    match a {
        Action::Switcher { .. } => Err("a switcher action runs in the switcher".into()),
        Action::Mixer { desk, .. } if !desk.is_empty() => {
            Err("a desk's snapshot by name goes over the switcher's connection".into())
        }
        Action::Mixer { url, snapshot, .. } => {
            match desk_address(url).map(|_| url.strip_prefix("osc://"))? {
                Some(to) => send_osc(to, "/snapshot/recall", &[json!(snapshot)]),
                None => {
                    let url = format!("{}/api/v1/snapshot_recall", url.trim_end_matches('/'));
                    let body = json!({"name": snapshot}).to_string();
                    web(
                        &url,
                        "POST",
                        &body,
                        &[(DESK_HEADER.into(), "1".into())],
                        &Default::default(),
                    )
                }
            }
        }
        Action::Http { method, url, body } => http_action(method, url, body, local),
        Action::Osc { to, path, args } => osc_action(to, path, args, local),
    }
}

/// A desk's address in a `mixer` action: `http(s)://host[:port]` or `osc://host:port`,
/// nothing after it (a `/` at most) — the action adds the snapshot command's own path,
/// so the address can't choose another of the desk's commands.
fn desk_address(url: &str) -> Result<(), String> {
    let bad = || {
        let shown = hide_password(url);
        format!("a desk's address is http(s)://host[:port] or osc://host:port, not {shown}")
    };
    let rest = ["http://", "https://", "osc://"]
        .iter()
        .find_map(|p| url.strip_prefix(p))
        .ok_or_else(bad)?;
    let host = rest.strip_suffix('/').unwrap_or(rest);
    if host.is_empty() || host.contains(['/', '?', '#', '@', '\\', ' ']) {
        return Err(bad());
    }
    Ok(())
}

/// A cue's web request: its address never this machine's unless `local`.
fn http_action(method: &str, url: &str, body: &str, local: bool) -> Result<(), String> {
    use idn_web::httpc::{Policy, not_this_machine};
    let policy = if local {
        Policy::default()
    } else {
        Policy::default().allowing(not_this_machine)
    };
    web(url, method, body, &[], &policy)
}

/// Its errors have `url` without its secrets, also where the answer quotes it (a page not
/// found often says its path and query): an error may outlast the cue that has the address.
fn web(
    url: &str,
    method: &str,
    body: &str,
    extra: &[(String, String)],
    policy: &idn_web::httpc::Policy,
) -> Result<(), String> {
    let mut headers = extra.to_vec();
    if !body.is_empty() {
        let json = body.trim_start().starts_with(['{', '[']);
        headers.push((
            "Content-Type".into(),
            if json {
                "application/json"
            } else {
                "text/plain"
            }
            .into(),
        ));
    }
    let b = (!body.is_empty()).then_some(body.as_bytes());
    let shown = hide_password(url);
    match idn_web::httpc::request_with(
        method,
        url,
        &headers,
        b,
        false,
        Duration::from_secs(5),
        policy,
    ) {
        Ok((s, _)) if (200..300).contains(&s) => Ok(()),
        Ok((s, b)) => Err(format!(
            "{shown}: {s} {}",
            hide_quoted(&String::from_utf8_lossy(&b), url, &shown)
                .chars()
                .take(120)
                .collect::<String>()
        )),
        // (Only a cue's web request has an address check: this machine's refused.)
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(format!(
            "{shown}: is this machine: not allowed here (`local_cue_web`)"
        )),
        Err(e) => {
            let why = hide_quoted(&e.to_string(), url, &shown);
            Err(format!("{shown}: {why}"))
        }
    }
}

/// `text`, about a request to `url` (its answer, why it failed), with that address as `shown`
/// where it quotes it: whole, from its path on, or its login.
fn hide_quoted(text: &str, url: &str, shown: &str) -> String {
    /// An address's login (`user:password@`), and its path and query, as a request has them
    /// (no `#` part); "" for one it doesn't have.
    fn parts(url: &str) -> [&str; 2] {
        let rest = url.split_once("://").map_or(url, |(_, r)| r);
        let rest = rest.split('#').next().unwrap_or(rest);
        let (host, target) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        [host.rfind('@').map_or("", |at| &host[..=at]), target]
    }
    let mut text = text.replace(url, shown);
    for (whole, hidden) in parts(url).into_iter().zip(parts(shown)) {
        if whole != hidden {
            text = text.replace(whole, hidden);
        }
    }
    text
}

/// A cue's OSC message (`to`: `host:port`, `[v6]:port`): never to this machine unless
/// `local` (`not_this_machine` on each address the name resolves to; the first allowed
/// one is sent to, nothing sent when none is).
fn osc_action(to: &str, path: &str, args: &[Value], local: bool) -> Result<(), String> {
    use idn_web::httpc::not_this_machine;
    let addrs = osc_addrs(to)?;
    let Some(addr) = addrs
        .iter()
        .copied()
        .find(|a| local || not_this_machine(a.ip()))
    else {
        return Err(if addrs.is_empty() {
            format!("OSC to {to}: no address")
        } else {
            format!("OSC to {to}: is this machine: not allowed here (`local_cue_web`)")
        });
    };
    send_osc_to(to, addr, path, args)
}

/// A desk's snapshot by OSC address (`mixer` with an `osc://` url: not limited, as a
/// desk's web address isn't), to the first address it resolves to.
fn send_osc(to: &str, path: &str, args: &[Value]) -> Result<(), String> {
    let to = to.strip_suffix('/').unwrap_or(to);
    let addr = osc_addrs(to)?
        .into_iter()
        .next()
        .ok_or_else(|| format!("OSC to {to}: no address"))?;
    send_osc_to(to, addr, path, args)
}

/// The addresses an OSC target (`host:port`, `[v6]:port`) resolves to.
fn osc_addrs(to: &str) -> Result<Vec<std::net::SocketAddr>, String> {
    use std::net::ToSocketAddrs;
    let (host, port) = idn_common::net::split_host(to);
    let Some(port) = port.filter(|p| *p != 0 && !host.is_empty()) else {
        return Err(format!("OSC to {to}: an address and port (host:port)"));
    };
    Ok((host, port)
        .to_socket_addrs()
        .map_err(|e| format!("OSC to {to}: {e}"))?
        .collect())
}

/// An OSC message sent to `addr` (`to` as given, for errors) from a socket of its family:
/// one bound to IPv4 can't send to an IPv6 address (a desk at `osc://[v6]:port` was never
/// reached).
fn send_osc_to(
    to: &str,
    addr: std::net::SocketAddr,
    path: &str,
    args: &[Value],
) -> Result<(), String> {
    let from = if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = std::net::UdpSocket::bind(from).map_err(|e| e.to_string())?;
    sock.send_to(&osc_message(path, args), addr)
        .map(|_| ())
        .map_err(|e| format!("OSC to {to}: {e}"))
}

/// An OSC message's bytes: numbers, strings, true/false (anything else as nil).
fn osc_message(path: &str, args: &[Value]) -> Vec<u8> {
    use idn_open_protocol::osc::{Arg, Message, encode};
    let args: Vec<Arg> = args
        .iter()
        .map(|v| match v {
            Value::Bool(b) => Arg::Bool(*b),
            Value::Number(n) if n.is_i64() => Arg::Int(
                n.as_i64()
                    .unwrap_or(0)
                    .clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            ),
            Value::Number(n) => Arg::Float(n.as_f64().unwrap_or(0.0) as f32),
            Value::String(s) => Arg::Str(s.clone()),
            _ => Arg::Nil,
        })
        .collect();
    encode(&Message::new(path, args))
}

/// Planning Center Services, with the user's own personal access token (an application
/// id and secret from api.planningcenteronline.com; nothing of ours in between).
pub struct Pco {
    pub app_id: String,
    pub secret: String,
}

const PCO: &str = "https://api.planningcenteronline.com/services/v2";

impl Pco {
    fn get(&self, path: &str) -> Result<Value, String> {
        let auth = format!(
            "Basic {}",
            idn_common::text::base64(format!("{}:{}", self.app_id, self.secret).as_bytes())
        );
        let url = format!("{PCO}{path}");
        match idn_web::httpc::request(
            "GET",
            &url,
            &[("Authorization".into(), auth)],
            None,
            false,
            Duration::from_secs(15),
        ) {
            Ok((200, b)) => serde_json::from_slice(&b).map_err(|e| format!("Planning Center: {e}")),
            Ok((401, _)) => Err(
                "Planning Center refused the token (check the application id and secret)".into(),
            ),
            Ok((s, _)) => Err(format!("Planning Center: {s}")),
            Err(e) => Err(format!("Planning Center: {e}")),
        }
    }

    /// The coming plans of every service type: `[{service_type, service_type_name, plan,
    /// title, dates}]`, soonest first within each type.
    pub fn plans(&self) -> Result<Vec<Value>, String> {
        let types = self.get("/service_types?per_page=25")?;
        let mut out = Vec::new();
        for t in types["data"].as_array().into_iter().flatten() {
            let id = t["id"].as_str().unwrap_or("");
            let name = t["attributes"]["name"].as_str().unwrap_or("");
            let plans = self.get(&format!(
                "/service_types/{id}/plans?filter=future&order=sort_date&per_page=8"
            ))?;
            for p in plans["data"].as_array().into_iter().flatten() {
                let a = &p["attributes"];
                out.push(json!({
                    "service_type": id, "service_type_name": name, "plan": p["id"],
                    "title": a["title"].as_str().filter(|t| !t.is_empty()).or(a["series_title"].as_str()).unwrap_or(""),
                    "dates": a["dates"],
                }));
            }
        }
        Ok(out)
    }

    /// A plan as a show: one cue an item, in the plan's order.
    pub fn import(&self, service_type: &str, plan: &str) -> Result<Show, String> {
        let p = self.get(&format!("/service_types/{service_type}/plans/{plan}"))?;
        let items = self.get(&format!(
            "/service_types/{service_type}/plans/{plan}/items?per_page=100&order=sequence"
        ))?;
        Ok(show_from_plan(&p["data"], &items))
    }
}

/// A plan and its items (Planning Center's JSON) as a show; headers stay as headings.
pub fn show_from_plan(plan: &Value, items: &Value) -> Show {
    let a = &plan["attributes"];
    let title = [
        a["series_title"].as_str(),
        a["title"].as_str(),
        a["dates"].as_str(),
    ]
    .into_iter()
    .flatten()
    .filter(|t| !t.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    let mut list: Vec<&Value> = items["data"]
        .as_array()
        .map(|v| v.iter().collect())
        .unwrap_or_default();
    list.sort_by_key(|i| i["attributes"]["sequence"].as_i64().unwrap_or(0));
    Show {
        name: title.clone(),
        source: format!("Planning Center: {title}"),
        cues: list
            .into_iter()
            .take(MAX_CUES)
            .map(|i| {
                let a = &i["attributes"];
                Cue {
                    name: a["title"].as_str().unwrap_or("").to_owned(),
                    notes: a["description"].as_str().unwrap_or("").to_owned(),
                    kind: match a["item_type"].as_str().unwrap_or("item") {
                        k @ ("song" | "media" | "header") => k.to_owned(),
                        _ => "item".to_owned(),
                    },
                    length: a["length"].as_f64().filter(|l| *l > 0.0),
                    follow: None,
                    actions: Vec::new(),
                }
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests;
