//! rclone run as its own program (`rclone rcd`), kept running ([`idn_common::supervisor::Keeper`]),
//! and its remote-control API: JSON over HTTP on this machine only (`127.0.0.1`), behind a
//! user and a password made for this run and given in its environment (not on its command
//! line, which other users of the machine can read).
//!
//! The speed it may take is given on its command line ([`Rclone::start_with`]) and may be
//! changed while it runs ([`Rclone::set_limit`], rclone's `core/bwlimit`): transfers under
//! way take a change at once. One changed so is given again, before its first call, to a
//! run of rclone started afresh by its keeper (which has its command line's).
//!
//! Its port is free when chosen, then let go of for rclone to take: another program may
//! take it first, or after rclone ended, before it is started again. A call carries the
//! password and the remote's sign-in, so one is made only while this run of rclone has
//! said it listens on that port ([`serving_line`]); while it does, the port is its own.

use idn_common::supervisor::{ChildSpec, Event, Keeper};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a start waits for rclone to answer.
const START_WAIT: Duration = Duration::from_secs(15);
/// The longest one call to rclone waits (a long job runs with `_async`, looked at in
/// short calls).
const CALL_WAIT: Duration = Duration::from_secs(120);
/// How many runs in a row may end without having listened on the port before rclone counts as
/// not to be reached on it any more ([`Rclone::is_deaf`]).
const DEAF_RUNS: u32 = 3;

/// rclone running, and the way to its remote-control API.
pub struct Rclone {
    /// `None` once stopped ([`Rclone::halt`]).
    keeper: Mutex<Option<Keeper>>,
    port: u16,
    /// This run of rclone said it listens on `port` (cleared as it starts and ends).
    serving: Arc<AtomicBool>,
    /// The runs begun since one last said so.
    unheard: Arc<AtomicU32>,
    auth: String,
    work: PathBuf,
    /// The secrets in what it was given (the remotes' connection strings): hidden
    /// wherever they stand in what it says.
    secrets: Arc<Mutex<BTreeSet<String>>>,
    /// The speed it is to take ([`Rclone::set_limit`]), and whether this run of rclone
    /// has it.
    limit: Arc<Mutex<Limit>>,
}

/// The speed an rclone is to take, as rclone writes it (empty: none), and whether its run
/// now has it: one started afresh by its keeper has its command line's.
struct Limit {
    wanted: String,
    holds: bool,
}

/// A speed as `core/bwlimit` takes it: none is `off`.
fn rate(limit: &str) -> &str {
    if limit.is_empty() { "off" } else { limit }
}

/// A secret shorter than this isn't looked for on its own in an error (it would hide
/// ordinary words).
const SECRET_LEAST: usize = 6;
/// At most this many secrets are remembered (remotes change rarely).
const SECRETS_MOST: usize = 64;

/// Whether `limit` is a speed as rclone writes it (`5M`, `500k`, `1M:off`), or empty (none).
///
/// One speed, or `UP:DOWN`; each a number with at most one unit (`B`, `k`, `M`, `G`, `T`,
/// `P`, with `i` or not) or `off`. A down side left empty (`5M:`) is none. A word that is
/// no speed would be no limit at all, silently: it is refused.
pub fn limit_ok(limit: &str) -> bool {
    let limit = limit.trim();
    if limit.is_empty() {
        return true;
    }
    let mut sides = limit.split(':');
    let (up, down) = (sides.next().unwrap_or(""), sides.next());
    sides.next().is_none() && side_ok(up) && down.is_none_or(|d| d.is_empty() || side_ok(d))
}

/// One side of a limit: `off`, or a number and at most one unit.
fn side_ok(side: &str) -> bool {
    if side == "off" {
        return true;
    }
    let end = side
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(side.len());
    let (number, unit) = side.split_at(end);
    number.starts_with(|c: char| c.is_ascii_digit())
        && number.parse::<f64>().is_ok_and(f64::is_finite)
        && matches!(
            unit.strip_suffix('i').unwrap_or(unit),
            "" | "B" | "b" | "k" | "K" | "M" | "G" | "T" | "P"
        )
        && unit != "i"
        && !unit.eq_ignore_ascii_case("bi")
}

/// rclone's flag for how long it tries for one connection: no longer than a look at a remote
/// waits for it (`reach`), nor than it does by itself.
fn contimeout(reach: Duration) -> String {
    format!("--contimeout={}s", reach.as_secs().clamp(1, 60))
}

impl Rclone {
    /// rclone started (the pinned one, [`crate::rclone_path`], checked), its config and
    /// cache in `work` (made if missing), once it answers; no speed limit.
    pub fn start(work: &Path) -> io::Result<Rclone> {
        Rclone::start_with(work, "")
    }

    /// [`Rclone::start`], its transfers (up and down) at most `limit` a second, as rclone
    /// writes it (`5M`; empty: no limit).
    pub fn start_with(work: &Path, limit: &str) -> io::Result<Rclone> {
        let limit = limit.trim();
        if !limit_ok(limit) {
            return Err(idn_common::err::invalid_input(
                "limit: as rclone writes it (5M, 500k), or empty",
            ));
        }
        let prog = crate::rclone_path()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, crate::NOT_INSTALLED))?;
        crate::checked(&prog)?;
        std::fs::create_dir_all(work.join("cache"))?;
        // (An empty config of its own: remotes come in each call, never from the
        // machine's own rclone setup.)
        let config = work.join("rclone.conf");
        if !config.exists() {
            idn_common::fsutil::write_private(&config, b"")?;
        }
        let port = free_port()?;
        let pass = idn_common::hex::hex(&idn_open_protocol::random::secure_random::<16>());
        let mut args = vec![
            "rcd".to_owned(),
            format!("--rc-addr=127.0.0.1:{port}"),
            format!("--config={}", config.display()),
            format!("--cache-dir={}", work.join("cache").display()),
            "--log-level=NOTICE".to_owned(),
            "--use-mmap".to_owned(),
            contimeout(crate::place::reach_set()),
        ];
        if !limit.is_empty() {
            args.push(format!("--bwlimit={limit}"));
        }
        let serving = Arc::new(AtomicBool::new(false));
        let seen = serving.clone();
        let unheard = Arc::new(AtomicU32::new(0));
        let runs = unheard.clone();
        let speed = Arc::new(Mutex::new(Limit {
            wanted: limit.to_owned(),
            holds: true,
        }));
        let (restarted, given) = (speed.clone(), limit.to_owned());
        // (Shared with the output's log: what rclone prints is hidden like what it answers.)
        let secrets = Arc::new(Mutex::new(BTreeSet::new()));
        let known = secrets.clone();
        let spec = ChildSpec::new(prog)
            .args(args)
            .foreign()
            .env("RCLONE_RC_USER", "idn")
            .env("RCLONE_RC_PASS", &pass)
            .log_as("rclone")
            .mask(move |t| hide_with(&known, t))
            .watch(move |_, e| match e {
                Event::Started => {
                    seen.store(false, Ordering::SeqCst);
                    runs.fetch_add(1, Ordering::SeqCst);
                    // (A run started afresh has its command line's speed.)
                    let mut l = restarted.lock_ok();
                    l.holds = l.wanted == given;
                }
                Event::Ended { .. } => seen.store(false, Ordering::SeqCst),
                Event::Line { text, .. } if serving_line(text, port) => {
                    runs.store(0, Ordering::SeqCst);
                    seen.store(true, Ordering::SeqCst)
                }
                Event::Line { .. } => {}
            });
        let r = Rclone {
            keeper: Mutex::new(Some(Keeper::start(spec))),
            port,
            serving,
            unheard,
            auth: format!("Basic {}", idn_common::text::base64(format!("idn:{pass}"))),
            work: work.to_owned(),
            secrets,
            limit: speed,
        };
        let end = Instant::now() + START_WAIT;
        loop {
            match r.call("rc/noopauth", &json!({})) {
                Ok(_) => return Ok(r),
                Err(e) if Instant::now() >= end => {
                    let line = r.state_line();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("rclone didn't start ({e}){line}"),
                    ));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    /// Its last line, as `: LINE` (or nothing).
    fn state_line(&self) -> String {
        self.keeper
            .lock_ok()
            .as_ref()
            .map(|k| k.state().line)
            .filter(|l| !l.is_empty())
            .map(|l| format!(": {l}"))
            .unwrap_or_default()
    }

    /// Whether it is running now.
    pub fn running(&self) -> bool {
        self.keeper.lock_ok().as_ref().is_some_and(|k| k.state().up)
    }

    /// Whether it stopped too often and isn't started again.
    pub fn gave_up(&self) -> bool {
        self.keeper
            .lock_ok()
            .as_ref()
            .is_none_or(|k| k.state().gave_up)
    }

    /// Whether run after run of it ended without listening on its port, as when another program
    /// took that while rclone was down: this one is of no more use, one started anew chooses
    /// another port.
    pub fn is_deaf(&self) -> bool {
        self.unheard.load(Ordering::SeqCst) > DEAF_RUNS
    }

    /// Its working folder (as given to [`Rclone::start`]).
    pub fn work(&self) -> &Path {
        &self.work
    }

    /// Its transfers (up and down, those under way too) at most `limit` a second from now
    /// on, as rclone writes it (`5M`, `1M:off` for up and down; empty: no limit). Kept for
    /// a run of rclone started afresh: given to it before its first call. The error:
    /// rclone couldn't be told now (it is told before its next call).
    pub fn set_limit(&self, limit: &str) -> io::Result<()> {
        let limit = limit.trim();
        if !limit_ok(limit) {
            return Err(idn_common::err::invalid_input(
                "limit: as rclone writes it (5M, 500k), or empty",
            ));
        }
        {
            let mut l = self.limit.lock_ok();
            if l.wanted == limit && l.holds {
                return Ok(());
            }
            l.wanted = limit.to_owned();
            l.holds = false;
        }
        self.keep_limit(CALL_WAIT)
    }

    /// The speed it is to take ([`Rclone::set_limit`]), as rclone writes it.
    pub fn limit(&self) -> String {
        self.limit.lock_ok().wanted.clone()
    }

    /// The speed set last given to this run of rclone, when it hasn't it yet.
    fn keep_limit(&self, most: Duration) -> io::Result<()> {
        let wanted = {
            let l = self.limit.lock_ok();
            if l.holds {
                return Ok(());
            }
            l.wanted.clone()
        };
        self.send("core/bwlimit", &json!({ "rate": rate(&wanted) }), most)?;
        let mut l = self.limit.lock_ok();
        if l.wanted == wanted {
            l.holds = true;
        }
        Ok(())
    }

    /// Calls `method` (`operations/list`, `job/status`…) with `params`: its answer, or its error
    /// (of kind [`io::ErrorKind::NotFound`] when rclone says the file or folder isn't there;
    /// [`io::ErrorKind::NotConnected`], nothing sent, when rclone isn't running or hasn't
    /// said it listens on its port: whatever listens there may not be rclone).
    pub fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
        // (A speed changed while it couldn't be told, or rclone started afresh since.)
        let _ = self.keep_limit(CALL_WAIT);
        self.send(method, params, CALL_WAIT)
    }

    /// [`Rclone::call`], its answer waited for `most` at the most.
    pub fn call_within(&self, method: &str, params: &Value, most: Duration) -> io::Result<Value> {
        let began = Instant::now();
        let _ = self.keep_limit(most);
        let left = most.saturating_sub(began.elapsed());
        self.send(method, params, left.max(Duration::from_millis(1)))
    }

    /// [`Rclone::call`] without the speed given first, waited for `most`.
    fn send(&self, method: &str, params: &Value, most: Duration) -> io::Result<Value> {
        if !(self.serving.load(Ordering::SeqCst) && self.running()) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("rclone {method}: rclone isn't listening on its port"),
            ));
        }
        self.learn(params);
        let url = format!("http://127.0.0.1:{}/{method}", self.port);
        let headers = [
            ("Authorization".to_owned(), self.auth.clone()),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ];
        let body = params.to_string();
        let (status, b) = idn_web::httpc::request(
            "POST",
            &url,
            &headers,
            Some(body.as_bytes()),
            false,
            most,
        )
        .map_err(|e| {
            // (rclone holds its answer while it tries to reach the remote.)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) {
                io::Error::new(
                    e.kind(),
                    format!(
                        "rclone {method}: no answer within {} s (the remote can't be reached: \
                         check its address and the network)",
                        most.as_secs().max(1)
                    ),
                )
            } else {
                e
            }
        })?;
        let mut v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        // (A finished job's error, asked for later than the job was given its remote.)
        if let Some(e) = v.get_mut("error").filter(|e| e.is_string()) {
            *e = Value::String(self.hide(e.as_str().unwrap_or("")));
        }
        if status != 200 {
            let why = v["error"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("HTTP {status}"));
            let kind = if not_found(status, &why) {
                io::ErrorKind::NotFound
            } else {
                io::ErrorKind::Other
            };
            return Err(io::Error::new(kind, format!("rclone {method}: {why}")));
        }
        Ok(v)
    }

    /// The secrets in `params` (in any text of it) remembered.
    fn learn(&self, params: &Value) {
        match params {
            Value::String(t) => {
                let found = secrets_in(t);
                if !found.is_empty() {
                    let mut known = self.secrets.lock_ok();
                    for s in found {
                        if s.chars().count() >= SECRET_LEAST && known.len() < SECRETS_MOST {
                            known.insert(s);
                        }
                    }
                }
            }
            Value::Array(l) => l.iter().for_each(|v| self.learn(v)),
            Value::Object(m) => m.values().for_each(|v| self.learn(v)),
            _ => {}
        }
    }

    /// `text` (something rclone said) with no secret of what it was given, wherever one
    /// stands, and none after a name that names one ([`hidden`]).
    pub fn hide(&self, text: &str) -> String {
        hide_with(&self.secrets, text)
    }

    /// Stops it and waits for its end.
    pub fn stop(self) {
        self.halt();
    }

    /// Stops it and waits for its end, where others still hold it (a place in use): what
    /// it sends or fetches ends with it, and every call after fails
    /// ([`io::ErrorKind::NotConnected`]).
    pub fn halt(&self) {
        let k = self.keeper.lock_ok().take();
        if let Some(k) = k {
            k.stop();
        }
    }
}

impl Drop for Rclone {
    fn drop(&mut self) {
        self.halt();
    }
}

/// Whether an error answer (HTTP `status`, rclone's `error`) says a file or folder isn't
/// there: rclone answers those with 404, and says "object not found" or "directory not
/// found". Never a refused sign-in ([`refused`]), whatever else it says: a wrong key must
/// not read as an empty folder.
fn not_found(status: u16, why: &str) -> bool {
    !refused(why)
        && (status == 404
            || why.contains("object not found")
            || why.contains("directory not found"))
}

/// `text` with each of the `known` secrets [`HIDDEN`] wherever it stands, and then
/// [`hidden`].
pub(crate) fn hide_with(known: &Mutex<BTreeSet<String>>, text: &str) -> String {
    let mut t = text.to_owned();
    // (The longest first: one secret may be the start of another.)
    let known = known.lock_ok();
    let mut all: Vec<&String> = known.iter().collect();
    all.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for s in all {
        t = t.replace(s.as_str(), HIDDEN);
    }
    hidden(&t)
}

/// What stands for a secret taken out of a text.
pub const HIDDEN: &str = "***";

/// What the name of an option of rclone's that holds something secret has in it, whatever
/// the kind of remote.
const SECRET_IN: &[&str] = &[
    "secret",
    "token",
    "password",
    "credential",
    "passphrase",
    "access_grant",
    // (Addresses with their signature or key in them.)
    "sas_url",
    "connection_string",
    // (Keys whose names don't end so: a key itself, one in base64, several.)
    "key_pem",
    "key_base64",
    "master_key",
    // (What a request or a session signs in with.)
    "headers",
    "cookie",
    "authorization",
    "session_id",
    // (A code of a second factor.)
    "2fa",
];

/// What such a name may end with. (Not anywhere in it: `key_file` is a path.)
const SECRET_END: &[&str] = &["key", "key_id", "pass"];

/// Whether `name` (a connection string's or a JSON map's) names something secret: a key,
/// a secret, a token, a password or what else signs in ([`SECRET_IN`], [`SECRET_END`]).
fn secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    SECRET_IN.iter().any(|w| n.contains(w)) || SECRET_END.iter().any(|w| n.ends_with(w))
}

/// `text` (an error of rclone's) with no secret in it: the value after every name that
/// names one ([`secret_name`]) is [`HIDDEN`], in a connection string (`name=value` up to
/// the next `,` or `:`, or quoted with `'`) and in JSON (`"name": "value"`). rclone is
/// given a remote as a connection string, and a sign-in as JSON: an error that repeats
/// either must not show its keys to whoever reads the error. So too in a remote that is
/// another's option (its quotes doubled), and what signs in within an address
/// (`scheme://user:password@host`).
pub fn hidden(text: &str) -> String {
    scan(text).0
}

/// The secrets a text (a connection string given to rclone) holds: the value after every
/// name that names one, as it is (its quotes off). An error may repeat one on its own,
/// as a store's answer does an access key ("access key AKID… is not allowed"): what
/// rclone was given is hidden in what it says ([`Rclone::call`]).
pub fn secrets_in(text: &str) -> Vec<String> {
    scan(text).1
}

/// What stands in the quotes at `c[at]` (a connection string's: a quote doubled is one of the
/// value's own), and where they end (the closing one, or the text's end). `None`: `\` stands
/// in double quotes, as other texts write them.
fn in_quotes(c: &[char], at: usize) -> Option<(String, usize)> {
    let q = c[at];
    let mut inner = String::new();
    let mut k = at + 1;
    while let Some(&x) = c.get(k) {
        if x == '\\' && q == '"' {
            return None;
        }
        if x == q {
            if c.get(k + 1) != Some(&q) {
                break;
            }
            k += 1;
        }
        inner.push(x);
        k += 1;
    }
    Some((inner, k))
}

/// The value at `c[at]` in quotes doubled `n` times over, of a remote in another's options
/// whose own quotes aren't in the text: the value, and where it ends. `None`: it isn't one.
fn in_doubled_quotes(c: &[char], at: usize) -> Option<(String, usize)> {
    let run = |from: usize| c[from..].iter().take_while(|x| **x == '\'').count();
    let opening = run(at);
    // (More than these are quotes at the start of the value itself, each doubled.)
    let n = 1usize << opening.checked_ilog2().map(|_| opening.trailing_zeros())?;
    let next = c.get(at + opening);
    let empty = next.is_none_or(|x| x.is_whitespace() || matches!(x, ',' | ':' | '"' | '}'));
    if n < 2 || empty {
        return None;
    }
    let mut k = at + opening;
    let (value, end) = loop {
        if k >= c.len() {
            break (&c[at + n..], c.len());
        }
        let here = run(k);
        if here % (2 * n) == n {
            break (&c[at + n..k + here - n], k + here);
        }
        k += here.max(1);
    };
    let value: String = value.iter().collect();
    Some((value.replace(&"'".repeat(2 * n), "'"), end))
}

/// Where what signs in ends (its `@`) in the address whose `scheme://` ends before `c[at]`,
/// when there is any: `user:password`, or of a web address (`web`) a name alone, which may be
/// a token.
fn signs_in(c: &[char], at: usize, web: bool) -> Option<usize> {
    let len = c[at..]
        .iter()
        .position(|x| x.is_whitespace() || x.is_control() || *x == '"')
        .unwrap_or(c.len() - at);
    let all = &c[at..at + len];
    let host = all
        .iter()
        .position(|x| matches!(x, '/' | '?' | '#'))
        .unwrap_or(len);
    let last = |s: &[char]| s.iter().rposition(|x| *x == '@');
    let end = last(&all[..host]).or_else(|| {
        // (A password with a `/` in it as it is: what follows the `:` is no port.)
        let colon = all[..host].iter().position(|x| *x == ':')?;
        let port = &all[colon + 1..host];
        let is_port = !port.is_empty() && port.iter().all(char::is_ascii_digit);
        if is_port || all[0] == '[' {
            return None;
        }
        last(all)
    })?;
    (end > 0 && (web || all[..end].contains(&':'))).then_some(at + end)
}

/// The secrets of what signs in within an address (`user:password`, or a token alone): as it
/// is, and as it is meant when it is written with `%`.
fn address_secrets(sign_in: &str) -> Vec<String> {
    let secret = sign_in.split_once(':').map_or(sign_in, |(_, p)| p);
    let mut all = vec![secret.to_owned()];
    if secret.contains('%') {
        all.extend(idn_common::text::percent_decode(secret, false));
    }
    all.retain(|s| !s.is_empty());
    all
}

/// `text` with each secret's value [`HIDDEN`], and those values.
fn scan(text: &str) -> (String, Vec<String>) {
    let mut found = Vec::new();
    let c: Vec<char> = text.chars().collect();
    let word = |x: char| x.is_ascii_alphanumeric() || x == '_';
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < c.len() {
        if !word(c[i]) {
            if c[i..].starts_with(&[':', '/', '/']) {
                let scheme = out.to_ascii_lowercase();
                let web = scheme.ends_with("http") || scheme.ends_with("https");
                if let Some(end) = signs_in(&c, i + 3, web) {
                    let sign_in: String = c[i + 3..end].iter().collect();
                    found.extend(address_secrets(&sign_in));
                    out.push_str("://");
                    out.push_str(HIDDEN);
                    i = end;
                    continue;
                }
            }
            out.push(c[i]);
            i += 1;
            continue;
        }
        let from = i;
        while i < c.len() && word(c[i]) {
            i += 1;
        }
        let name: String = c[from..i].iter().collect();
        out.push_str(&name);
        // What follows the name: `=`, or (a JSON name, in quotes) `":`.
        let mut j = i;
        let json = from > 0 && c[from - 1] == '"' && c.get(j) == Some(&'"');
        if json {
            j += 1;
        }
        while c.get(j).is_some_and(|x| *x == ' ') {
            j += 1;
        }
        let doubles = match c.get(j) {
            Some('=') => true,
            Some(':') if json => false,
            _ => continue,
        };
        j += 1;
        while c.get(j).is_some_and(|x| *x == ' ') {
            j += 1;
        }
        if !secret_name(&name) {
            // (What stands in its quotes may be a remote of its own: looked into as it is
            // without them, and written with them again.)
            if doubles
                && let Some(q @ ('\'' | '"')) = c.get(j).copied()
                && let Some((inner, end)) = in_quotes(&c, j)
            {
                let (shown, secrets) = scan(&inner);
                out.extend(&c[i..=j]);
                out.push_str(&shown.replace(q, &format!("{q}{q}")));
                found.extend(secrets);
                i = end;
            }
            continue;
        }
        if doubles && let Some((value, end)) = in_doubled_quotes(&c, j) {
            out.extend(&c[i..j]);
            out.push_str(HIDDEN);
            found.push(value);
            i = end;
            continue;
        }
        // The value: quoted (the quote doubled inside a connection string's, `\` before a
        // quote in JSON's), or up to what ends a plain one.
        let end = match c.get(j) {
            Some(q @ ('\'' | '"')) => {
                let mut k = j + 1;
                let end = loop {
                    match c.get(k) {
                        None => break k,
                        Some('\\') if *q == '"' => k += 2,
                        Some(x) if x == q && doubles && c.get(k + 1) == Some(q) => k += 2,
                        Some(x) if x == q => break k + 1,
                        Some(_) => k += 1,
                    }
                };
                end.min(c.len())
            }
            _ => {
                let mut k = j;
                while c.get(k).is_some_and(|x| {
                    !(x.is_whitespace() || matches!(x, ',' | ':' | '"' | '\'' | '}' | '&'))
                }) {
                    k += 1;
                }
                k
            }
        };
        out.extend(&c[i..j]);
        out.push_str(HIDDEN);
        let value: String = c[j..end].iter().collect();
        found.push(match value.chars().next() {
            Some('\'') if value.len() >= 2 && value.ends_with('\'') => {
                value[1..value.len() - 1].replace("''", "'")
            }
            Some('"') if value.len() >= 2 && value.ends_with('"') => {
                let value = value[1..value.len() - 1].replace("\\\"", "\"");
                if doubles {
                    value.replace("\"\"", "\"")
                } else {
                    value
                }
            }
            _ => value,
        });
        i = end;
    }
    (out, found)
}

/// Whether rclone's error says the remote refused the sign-in ([`sign_in_refused`]) or the
/// access (a 403).
pub fn refused(why: &str) -> bool {
    const SAID: &[&str] = &[
        "status code: 403",
        "Error 403",
        "HTTP 403",
        "Forbidden",
        "AccessDenied",
    ];
    sign_in_refused(why) || SAID.iter().any(|s| why.contains(s))
}

/// Whether rclone's error says the remote refused the sign-in itself (a 401, an expired or
/// withdrawn Google sign-in, an S3 store's codes for a wrong key or clock), not what was
/// asked for: the same call works once the sign-in is put right.
pub fn sign_in_refused(why: &str) -> bool {
    const SAID: &[&str] = &[
        "status code: 401",
        "Error 401",
        "HTTP 401",
        "Unauthorized",
        "SignatureDoesNotMatch",
        "RequestTimeTooSkewed",
        "InvalidAccessKeyId",
        "InvalidToken",
        "ExpiredToken",
        "invalid_grant",
        "invalid_client",
        "unauthorized_client",
    ];
    SAID.iter().any(|s| why.contains(s))
}

/// The hashes copies may be checked with, the first a remote has taken.
const HASHES: [&str; 3] = ["md5", "sha1", "sha256"];

/// A hash's name as rclone's calls take it (`SHA-1` → `sha1`).
fn hash_name(k: &str) -> String {
    k.chars()
        .filter(|c| *c != '-')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The hash to check copies with in a remote, from rclone's `operations/fsinfo` answer:
/// the first of [`HASHES`] it has, unless its hashes are slow to make (a share's or a
/// folder's: read whole each time; rclone's own check of each copy covers those).
pub fn pick_hash(info: &Value) -> Option<String> {
    if info["Features"]["SlowHash"] == true {
        return None;
    }
    let have: Vec<String> = info["Hashes"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(hash_name)
        .collect();
    HASHES
        .into_iter()
        .find(|k| have.iter().any(|h| h.as_str() == *k))
        .map(str::to_owned)
}

/// A finished job's end, from rclone's `job/status` answer: its output, or its error (of
/// kind [`io::ErrorKind::NotFound`] when what it was given isn't there).
pub fn job_result(method: &str, s: &Value) -> io::Result<Value> {
    if s["success"] == true {
        return Ok(s["output"].clone());
    }
    let why = &hidden(s["error"].as_str().unwrap_or("failed"));
    let kind = if !refused(why)
        && (why.contains("object not found") || why.contains("directory not found"))
    {
        io::ErrorKind::NotFound
    } else {
        io::ErrorKind::Other
    };
    Err(io::Error::new(kind, format!("rclone {method}: {why}")))
}

/// Whether rclone's line `text` says it listens on `127.0.0.1:port` (`Serving remote
/// control on http://127.0.0.1:PORT/`): written once it holds the port.
fn serving_line(text: &str, port: u16) -> bool {
    let Some(at) = text.find("Serving remote control on ") else {
        return false;
    };
    let addr = format!("127.0.0.1:{port}");
    // (The address alone or in a list: `http://…/` or `[http://…/]`.)
    text[at..].split_whitespace().any(|w| {
        w.trim_matches(|c| matches!(c, '[' | ']' | '"' | ','))
            .trim_start_matches("http://")
            .trim_end_matches('/')
            == addr
    })
}

/// A port free on `127.0.0.1` now.
pub(crate) fn free_port() -> io::Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An error that repeats the remote it was given, or a sign-in, shows no key.
    #[test]
    fn an_error_shows_no_secret() {
        let e = "failed to make \":s3,provider=Minio,access_key_id=AKIDEXAMPLE,\
                 secret_access_key='s,e:c''r',endpoint='http://10.0.0.5:9000':bucket/x\": no route";
        let h = hidden(e);
        assert_eq!(
            h,
            "failed to make \":s3,provider=Minio,access_key_id=***,\
             secret_access_key=***,endpoint='http://10.0.0.5:9000':bucket/x\": no route"
        );
        let h = hidden(
            r#"bad token {"access_token":"ya29.a","refresh_token": "1//0g\"x","expiry":"2026"} here"#,
        );
        assert_eq!(
            h,
            r#"bad token {"access_token":***,"refresh_token": ***,"expiry":"2026"} here"#
        );
        assert_eq!(
            hidden(":drive,client_id=id,client_secret=abc,token='{\"access_token\":\"t\"}':IDN"),
            ":drive,client_id=id,client_secret=***,token=***:IDN"
        );
        // What names no secret, or gives none, stays.
        for same in [
            "object not found",
            "invalid token: unexpected end",
            "the key is missing",
            "status code: 403, request id: 17A=",
            "",
        ] {
            assert_eq!(hidden(same), same);
        }
        // The secrets themselves, their quotes off.
        assert_eq!(
            secrets_in(e),
            ["AKIDEXAMPLE".to_owned(), "s,e:c'r".to_owned()]
        );
        assert!(secrets_in("object not found").is_empty());
        // An unfinished quote hides the rest.
        assert_eq!(hidden("secret_access_key='abc"), "secret_access_key=***");
    }

    /// Every option of rclone's that signs in is hidden, whatever it is called; those that
    /// don't stay readable.
    #[test]
    fn every_option_that_signs_in_is_hidden() {
        for name in [
            "key_pem",
            "key_file_pass",
            "passphrase",
            "access_grant",
            "api_key",
            "pass",
            "password2",
            "bearer_token",
            "headers",
            "sas_url",
            "connection_string",
            "service_account_credentials",
            "application_credential_secret",
            "sse_customer_key_base64",
            "private_access_key",
            "authorization",
            "master_key",
            "session_id",
            "cookies",
            "2fa",
        ] {
            let fs = format!(":kind,host=nas,{name}='s,e:cret-1',user=a:path");
            let shown = format!(":kind,host=nas,{name}=***,user=a:path");
            assert_eq!(hidden(&fs), shown);
            assert_eq!(secrets_in(&fs), ["s,e:cret-1"], "{name}");
            let json = format!(r#"{{"{name}": "s-1", "host": "nas"}}"#);
            assert_eq!(
                hidden(&json),
                format!(r#"{{"{name}": ***, "host": "nas"}}"#)
            );
            // (Repeated on its own.)
            let known = Mutex::new(secrets_in(&fs).into_iter().collect());
            assert_eq!(hide_with(&known, "bad s,e:cret-1 given"), "bad *** given");
        }
        let plain = ":sftp,host=nas,user=a,port=22,key_file=/k/id,pubkey_file=/k/id.pub,\
                     known_hosts_file=/k/known,sse_customer_algorithm=AES256:path";
        assert_eq!(hidden(plain), plain);
        assert!(secrets_in(plain).is_empty());
    }

    /// A remote in another's options, its quotes doubled at each step, shows no secret either,
    /// and stays as it was but for them.
    #[test]
    fn a_remote_in_another_s_options_shows_no_secret() {
        let doubled = |s: &str| s.replace('\'', "''");
        let inner = ":sftp,host=nas,pass='a,b:c''d',user=me:media";
        let shown = ":sftp,host=nas,pass=***,user=me:media";
        let one = format!(":crypt,remote='{}',password='x y,z':", doubled(inner));
        assert_eq!(
            hidden(&one),
            format!(":crypt,remote='{shown}',password=***:")
        );
        assert_eq!(secrets_in(&one), ["a,b:c'd", "x y,z"]);
        let two = format!("bad \":chunker,remote='{}':x\": no route", doubled(&one));
        let inside = doubled(&format!(":crypt,remote='{shown}',password=***:"));
        assert_eq!(
            hidden(&two),
            format!("bad \":chunker,remote='{inside}':x\": no route")
        );
        assert_eq!(secrets_in(&two), ["a,b:c'd", "x y,z"]);
        // In double quotes.
        let other = r#":crypt,remote=":sftp,pass=""a,b"",host=nas:m":"#;
        assert_eq!(
            hidden(other),
            r#":crypt,remote=":sftp,pass=***,host=nas:m":"#
        );
        assert_eq!(secrets_in(other), ["a,b"]);
        // A part of it alone, without the quotes around.
        assert_eq!(hidden("at pass=''a,b'',user=me:m"), "at pass=***,user=me:m");
        assert_eq!(
            secrets_in("pass=''''a,''''''''b'''',user=me"),
            ["a,'b"],
            "twice over"
        );
        assert_eq!(hidden("pass='',user=me:m"), "pass=***,user=me:m");
        // Nothing secret: as it was, an end cut off too.
        for same in [
            ":crypt,remote=':sftp,host=''n,s'':m',x=1:",
            "name='it''s",
            "name=\"a\\\"b\" c",
        ] {
            assert_eq!(hidden(same), same);
        }
    }

    /// What signs in within an address is hidden, in an option or anywhere in a text.
    #[test]
    fn an_address_shows_no_sign_in() {
        for (text, shown) in [
            (
                ":webdav,url='https://me:p%40ss:w@nas.lan:8443/dav',vendor=other:x",
                ":webdav,url='https://***@nas.lan:8443/dav',vendor=other:x",
            ),
            (
                "proxyconnect http://me:a@b@10.0.0.9:3128: refused",
                "proxyconnect http://***@10.0.0.9:3128: refused",
            ),
            (
                "parse \"http://me:a/b@proxy:3128\": invalid port",
                "parse \"http://***@proxy:3128\": invalid port",
            ),
            ("HTTPS://tok123456@host/x", "HTTPS://***@host/x"),
            ("socks5://me:pw@h:1080,b", "socks5://***@h:1080,b"),
            (
                ":x,http_proxy='http://me:it''s@h:1':m",
                ":x,http_proxy='http://***@h:1':m",
            ),
            (
                r#"{"https_proxy": "http://me:pw@h:1"}"#,
                r#"{"https_proxy": "http://***@h:1"}"#,
            ),
        ] {
            assert_eq!(hidden(text), shown);
            assert_eq!(hidden(shown), shown);
        }
        for same in [
            "https://nas.lan:8443/dav/a@b",
            "http://[fe80::1]:80/a@b",
            "sftp://git@host/x",
            "get http://nas.lan: me@x is away",
            "a://",
        ] {
            assert_eq!(hidden(same), same);
        }
        let proxy = ":x,http_proxy='http://me:p%40ssword@h:1':m";
        assert_eq!(secrets_in(proxy), ["p%40ssword", "p@ssword"]);
        assert!(secrets_in(":x,url='http://me:@h:1':m").is_empty());
    }

    /// A line of rclone's own output (what its log gets) shows no access key, whether
    /// the key was given in an S3 remote's call or inline in a connection string.
    #[test]
    fn a_log_line_shows_no_key() {
        let known = Mutex::new(BTreeSet::new());
        // A key learned from what rclone was given, repeated on its own.
        let given =
            ":s3,provider=Minio,access_key_id=GKTEST0123456789ab,secret_access_key=sEcReT99xyz:bkt";
        known.lock_ok().extend(secrets_in(given));
        let line = "ERROR : Access key GKTEST0123456789ab is not allowed to create buckets";
        assert_eq!(
            hide_with(&known, line),
            "ERROR : Access key *** is not allowed to create buckets"
        );
        // A connection string inline in a line, with nothing learned.
        let none = Mutex::new(BTreeSet::new());
        let inline = "ERROR : failed to make \":s3,access_key_id=GKOTHER0123,secret_access_key=zzTop1234:b\": no route";
        let h = hide_with(&none, inline);
        assert!(
            !h.contains("GKOTHER0123") && !h.contains("zzTop1234"),
            "{h}"
        );
        assert_eq!(hide_with(&none, "NOTICE: Serving"), "NOTICE: Serving");
    }

    #[test]
    fn what_counts_as_not_there() {
        assert!(not_found(404, ""));
        assert!(not_found(500, "directory not found"));
        assert!(not_found(500, "object not found"));
        assert!(!not_found(500, "couldn't connect"));
        // A refused sign-in is never "not there".
        assert!(!not_found(
            404,
            "directory not found: SignatureDoesNotMatch: status code: 403"
        ));
        assert!(!not_found(500, "AccessDenied: Access Denied"));
        assert!(refused(
            "oauth2: \"invalid_grant\" \"Token has been expired or revoked.\""
        ));
        assert!(!refused("object not found"));
        for (why, sign_in) in [
            (
                "oauth2: \"invalid_grant\" \"Token has been expired or revoked.\"",
                true,
            ),
            ("googleapi: Error 401: Invalid Credentials, authError", true),
            ("ExpiredToken: status code: 400", true),
            ("SignatureDoesNotMatch: status code: 403", true),
            ("googleapi: Error 403: insufficientFilePermissions", false),
            ("AccessDenied: Access Denied. status code: 403", false),
        ] {
            assert!(refused(why), "{why}");
            assert_eq!(sign_in_refused(why), sign_in, "{why}");
        }
    }

    #[test]
    fn listening_as_rclone_says_it() {
        let l = "2026/01/02 03:04:05 NOTICE: Serving remote control on http://127.0.0.1:5572/";
        assert!(serving_line(l, 5572));
        // Another port (one that starts alike too), or another line: not it.
        assert!(!serving_line(l, 557));
        assert!(!serving_line(l, 55720));
        assert!(!serving_line(
            "ERROR: Failed to start remote control: listen tcp 127.0.0.1:5572: bind",
            5572
        ));
        assert!(!serving_line("", 5572));
        // The address in a list, as newer versions write it.
        assert!(serving_line(
            "NOTICE: Serving remote control on [http://127.0.0.1:5572/]",
            5572
        ));
    }

    #[test]
    fn speeds_as_rclone_writes_them() {
        assert!(limit_ok(""));
        assert!(limit_ok("5M"));
        assert!(limit_ok("1M:off"));
        assert!(!limit_ok("5M --config=x"));
        for ok in [
            "500k", "1.5M", "5Mi", "5M:", "off", "off:2M", "50M:2M", "0.001G", "100", "8B",
        ] {
            assert!(limit_ok(ok), "{ok}");
        }
        for no in [
            "fast", "1G:fast", "-5M", "5MM", "M", ".5M", "5M:2M:1M", ":5M", "5 M", "1e3", "5i",
            "5Bi", "OFF", "5M,2M",
        ] {
            assert!(!limit_ok(no), "{no}");
        }
        // As `core/bwlimit` takes them: none is "off".
        assert_eq!(rate(""), "off");
        assert_eq!(rate("2.5M"), "2.5M");
    }

    #[test]
    fn the_hash_copies_are_checked_with() {
        let s3 = json!({"Name": "s3", "Hashes": ["md5"], "Features": {"SlowHash": false}});
        assert_eq!(pick_hash(&s3).as_deref(), Some("md5"));
        let drive = json!({"Hashes": ["sha256", "sha1", "md5"], "Features": {}});
        assert_eq!(pick_hash(&drive).as_deref(), Some("md5"));
        let local = json!({"Hashes": ["md5", "sha1"], "Features": {"SlowHash": true}});
        assert_eq!(pick_hash(&local), None);
        assert_eq!(pick_hash(&json!({"Hashes": ["quickxor"]})), None);
        assert_eq!(pick_hash(&json!({})), None);
    }

    #[test]
    fn jobs_ended() {
        let ok = json!({"finished": true, "success": true, "error": "",
            "output": {"hash": "abc", "hashType": "md5"}});
        assert_eq!(
            job_result("operations/hashsumfile", &ok).unwrap()["hash"],
            "abc"
        );
        let gone = json!({"finished": true, "success": false, "error": "object not found"});
        assert_eq!(
            job_result("operations/copyfile", &gone).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let failed = json!({"finished": true, "success": false, "error": "quota exceeded"});
        assert_eq!(
            job_result("operations/copyfile", &failed)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
    }
}
