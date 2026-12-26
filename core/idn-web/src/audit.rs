//! The audit (idn-site-manager.md §SM.3.3, idn-site-manager.md §SM.3.6): every change, who made it, from where, and
//! whether it was done, one JSON object a line in `audit.jsonl`, oldest first:
//! `{"at", "user", "peer", "client", "action", "ok", "error", "detail"}`. Each engine
//! (the desk, the switcher, IDN Data, the Node's panel) keeps one in its state folder; so
//! does a Site Manager without its store's audit. A Site Manager with one gives its audit
//! a [`Sink`] ([`Audit::set_sink`]): the lines then go into the store's `audit` table, the
//! site's one audit, and are read back from there.
//!
//! Kept for two years, and past 50,000 lines the newest 40,000. An engine's continuous
//! moves (a fader dragged: one control, one caller, changes under a second apart) are one
//! line with the last value and `"repeats"`, so that a service's fader rides don't push
//! the year's changes out.
//!
//! A line that can be written nowhere (a full disk) is held in memory ([`Held`]) and
//! written, in its place in the order, once there is room again.

use super::auth::Who;
use super::ring::Ring;
use idn_common::sync::LockOk as _;
use idn_common::text::url_host_only;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The audit's file in its folder.
pub const FILE: &str = "audit.jsonl";
/// Trimmed past this many lines, to the newest [`KEEP`].
pub const MAX: usize = 50_000;
pub const KEEP: usize = 40_000;
/// Lines older than this are dropped when trimming (two years).
pub const DAYS: u64 = 2 * 365;
/// The newest lines also kept in memory (the push channel's, and an audit without a
/// folder).
const RECENT: usize = 1000;
/// The most lines held in memory while they can be written nowhere ([`Held`]).
pub const HELD_MAX: usize = 1000;
/// How long after a try that failed the lines held are tried again when no other line comes.
pub const HELD_RETRY: Duration = Duration::from_secs(10);
/// A continuous move's line is written once its control is still this long…
const QUIET: Duration = Duration::from_secs(1);
/// …or after this long at most.
const LONGEST: Duration = Duration::from_secs(10);

/// Body fields never written to an audit.
pub const SECRET: &[&str] = &[
    "password",
    // (An SMB share's, as a storage location or a backup's destination takes it.)
    "pass",
    "passphrase",
    "pin",
    "lan_password",
    "sitemanager_password",
    // (A join code typed in the Node's panel, live for 10 minutes.)
    "code",
    "data",
    "token",
    // (A Google service account's key, as a Drive destination takes it: its private key
    // is inside.)
    "service_account",
    // (A file with every storage location's sign-in, sealed.)
    "recovery",
];

/// Whether body field `k` is a secret: one of [`SECRET`], or named as one (`panel_pin`,
/// `pairing_code`, `site_password`, `api_token`: the Node panel's simple-mode PIN was
/// written in clear; a storage's `secret_key`, `access_key` and `client_secret`), or a
/// storage's connection string (`fs`: its sign-in is inside).
fn secret(k: &str) -> bool {
    SECRET.contains(&k)
        || k == "fs"
        || k.contains("secret")
        || [
            "_pin",
            "password",
            "passphrase",
            "_code",
            "token",
            "_key",
            "_key_id",
        ]
        .iter()
        .any(|end| k.ends_with(end))
}

/// Whether a text value carries a sign-in whatever its field is called: a connection
/// string or a list of options with a secret among them (`…,secret_access_key=…`,
/// `pass=…`).
fn secret_text(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    [
        "secret",
        "password=",
        "pass=",
        "passphrase=",
        "token=",
        "_key=",
        "key_id=",
        // (The address a sign-in ends on.)
        "?code=",
        "&code=",
    ]
    .iter()
    .any(|m| {
        l.find(m)
            .is_some_and(|i| m.ends_with('=') || l[i..].contains('='))
    })
}

/// The most bytes a line's `detail` keeps: a larger one (a refused command's whole body,
/// sent by any caller) is replaced by its size, so callers can't swell the audit.
pub const MAX_DETAIL: usize = 4096;
/// Objects keep this many keys and arrays this many items, to this depth.
const MAX_ITEMS: usize = 64;
const MAX_DEPTH: usize = 8;

/// `v` with secret fields ([`secret`]) replaced by `…`, strings cut at 200 characters,
/// objects at 64 keys and arrays at 64 items, 8 levels deep at most.
pub fn redact(v: &Value) -> Value {
    redact_at(v, 0)
}

fn redact_at(v: &Value, depth: usize) -> Value {
    if depth >= MAX_DEPTH && (v.is_object() || v.is_array()) {
        return Value::String("…".into());
    }
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .take(MAX_ITEMS)
                .map(|(k, x)| {
                    let x = if secret(k) {
                        Value::String("…".into())
                    } else {
                        redact_at(x, depth + 1)
                    };
                    (k.chars().take(200).collect(), x)
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(
            a.iter()
                .take(MAX_ITEMS)
                .map(|x| redact_at(x, depth + 1))
                .collect(),
        ),
        // An address keeps only its scheme and host: a stream key is in its path
        // (`rtmp://…/live2/KEY`), a camera's password in `user:pass@` or the query (the
        // switcher's audit kept them, readable with a read token).
        Value::String(s) if s.contains("://") => Value::String(url_host_only(s)),
        Value::String(s) if secret_text(s) => Value::String("…".into()),
        Value::String(s) if s.chars().count() > 200 => {
            Value::String(s.chars().take(200).chain(['…']).collect())
        }
        _ => v.clone(),
    }
}

/// A line's `detail`: [`redact`]ed, and replaced by `{"cut": true, "bytes"}` when it is
/// still over [`MAX_DETAIL`].
pub fn detail_of(v: &Value) -> Value {
    let d = redact(v);
    let bytes = d.to_string().len();
    if bytes > MAX_DETAIL {
        json!({ "cut": true, "bytes": bytes })
    } else {
        d
    }
}

/// The most characters of a line's own text fields ([`cut_line`]).
const MAX_FIELD: usize = 256;

/// A line's text fields beside its `detail` (who, from where, what, why not) cut at
/// [`MAX_FIELD`] characters. (Their text may come from outside: one name of megabytes was
/// one line of megabytes, and in the file it pushed every older line out.)
fn cut_line(line: &mut Value) {
    for k in ["user", "peer", "client", "machine", "action", "error"] {
        let Some(Value::String(s)) = line.get_mut(k) else {
            continue;
        };
        if let Some((at, _)) = s.char_indices().nth(MAX_FIELD) {
            s.truncate(at);
            s.push('…');
        }
    }
}

/// Fields that say which control a change is for (compared exactly when lines are
/// joined); other numbers are the values that move.
const IDS: &[&str] = &[
    "n", "id", "index", "channel", "ch", "bus", "group", "matrix", "fx", "dca", "aux", "input",
    "output", "mix", "layer", "overlay", "slot", "band", "item", "to", "from", "scene",
];

/// What makes two changes the same control's: the caller, the action, the body's keys,
/// and every value but the moving numbers.
fn control_key(user: &str, peer: &str, client: &str, action: &str, detail: &Value) -> String {
    let shape = match detail {
        Value::Object(m) => {
            let mut parts: Vec<String> = m
                .iter()
                .map(|(k, v)| match v {
                    Value::Number(_) if !IDS.contains(&k.as_str()) => format!("{k}=#"),
                    v => format!("{k}={v}"),
                })
                .collect();
            parts.sort();
            parts.join("\u{1f}")
        }
        v => v.to_string(),
    };
    format!("{user}\u{1e}{peer}\u{1e}{client}\u{1e}{action}\u{1e}{shape}")
}

/// Where an audit's lines go instead of its file: the Site Manager's store (§SM.3.3).
pub trait Sink: Send + Sync {
    /// One line written (redacted, `repeats` set when joined); `false`: not taken (the
    /// sink is gone), the line goes to the file instead.
    fn write(&self, line: &Value) -> bool;
    /// The newest `n` lines, newest first; `None`: not there (the file is read instead).
    fn newest(&self, n: usize) -> Option<Vec<Value>>;
    /// The newest `n` lines numbered after `after` (each line's `seq`), newest first;
    /// `None`: not there. By default only `after` 0 is answered, as [`newest`](Self::newest).
    fn newest_after(&self, after: u64, n: usize) -> Option<Vec<Value>> {
        if after == 0 { self.newest(n) } else { None }
    }
}

/// Audit lines that could be written nowhere (a full disk), held in memory until they can
/// be: oldest first, [`HELD_MAX`] at most, those past it counted as lost.
#[derive(Debug, Default)]
pub struct Held {
    lines: VecDeque<Value>,
    /// Those there was no room for, and those written, since the first was held.
    lost: u64,
    written: u64,
    /// When they were last tried.
    tried: Option<Instant>,
}

impl Held {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// How long until the lines held are due to be tried again; `None`: there are none.
    pub fn wait(&self) -> Option<Duration> {
        let tried = self.tried.filter(|_| !self.is_empty())?;
        Some(HELD_RETRY.saturating_sub(tried.elapsed()))
    }

    /// Whether there are lines held whose next try is due.
    pub fn due(&self) -> bool {
        self.wait().is_some_and(|w| w.is_zero())
    }

    /// Writes the lines held by `out`, oldest first and `most` at a time, then `lines`; from
    /// the first it doesn't take on, they are held. What there is to say of it in the log:
    /// once when lines begin to be held, when the first is lost, and when all are written.
    pub fn write(
        &mut self,
        lines: &[Value],
        most: usize,
        mut out: impl FnMut(&[Value]) -> std::io::Result<()>,
    ) -> Option<String> {
        let held_before = !self.is_empty();
        let mut failed = None;
        while failed.is_none() && !self.lines.is_empty() {
            let n = self.lines.len().min(most.max(1));
            match out(&self.lines.make_contiguous()[..n]) {
                Ok(()) => {
                    self.lines.drain(..n);
                    self.written += n as u64;
                }
                Err(e) => failed = Some(e),
            }
        }
        if failed.is_none() && !lines.is_empty() {
            failed = out(lines).err();
        }
        let Some(e) = failed else {
            let was = std::mem::take(self);
            return held_before.then(|| match was.lost {
                0 => format!("the {} lines held in memory are written", was.written),
                n => format!(
                    "the {} lines held in memory are written; {n} after them were lost",
                    was.written
                ),
            });
        };
        self.tried = Some(Instant::now());
        let room = HELD_MAX.saturating_sub(self.lines.len()).min(lines.len());
        self.lines.extend(lines[..room].iter().cloned());
        let none_lost = self.lost == 0;
        self.lost += (lines.len() - room) as u64;
        if !held_before {
            Some(format!("{e} (held in memory until it can be written)"))
        } else if none_lost && self.lost > 0 {
            Some(format!(
                "{HELD_MAX} lines are held in memory, those after them are lost ({e})"
            ))
        } else {
            None
        }
    }
}

struct Pending {
    key: String,
    line: Value,
    first: Instant,
    last: Instant,
    repeats: u64,
}

#[derive(Default)]
struct Inner {
    /// The newest lines written, numbered (the push channel's place).
    recent: Ring<Value, RECENT>,
    pending: Option<Pending>,
    /// The lines neither the sink nor the file took.
    held: Held,
}

/// An audit, in a folder (`audit.jsonl`) or, without one, the newest lines in memory.
pub struct Audit {
    path: Option<PathBuf>,
    /// Whether continuous moves are joined (the engines'; not the Site Manager's).
    join: bool,
    inner: Mutex<Inner>,
    /// Where the lines go instead of the file, once set.
    sink: Mutex<Option<Arc<dyn Sink>>>,
}

impl std::fmt::Debug for Audit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Audit({:?})", self.path)
    }
}

impl Audit {
    /// The audit in `dir` (none: in memory only), each change a line of its own.
    pub fn new(dir: Option<&Path>) -> Arc<Audit> {
        Arc::new(Audit {
            path: dir.map(|d| d.join(FILE)),
            join: false,
            inner: Mutex::default(),
            sink: Mutex::new(None),
        })
    }

    /// An engine's audit in `dir`: continuous moves of one control joined into a line,
    /// written once the control is still for a second (by a thread of its own).
    pub fn for_engine(dir: Option<&Path>) -> Arc<Audit> {
        if let Some(d) = dir {
            let _ = std::fs::create_dir_all(d);
        }
        let a = Arc::new(Audit {
            path: dir.map(|d| d.join(FILE)),
            join: true,
            inner: Mutex::default(),
            sink: Mutex::new(None),
        });
        let weak = Arc::downgrade(&a);
        let _ = std::thread::Builder::new()
            .name("idn-audit".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(250));
                    let Some(a) = weak.upgrade() else { return };
                    a.flush_if_quiet();
                }
            });
        a
    }

    /// Sends the lines from now on to `sink` instead of the file (the Site Manager's
    /// store); the file is read and written again while the sink takes none.
    pub fn set_sink(&self, sink: Arc<dyn Sink>) {
        *self.sink.lock_ok() = Some(sink);
    }

    /// Whether a sink takes the lines ([`set_sink`](Self::set_sink)).
    pub fn has_sink(&self) -> bool {
        self.sink.lock_ok().is_some()
    }

    /// A line made by the caller, with fields of its own beside the usual ones (the Site
    /// Manager's `machine`): its `detail` redacted here, `at` set when missing. Written
    /// at once (never joined).
    pub fn write_line(&self, mut line: Value) {
        if let Some(d) = line.get("detail").map(detail_of) {
            line["detail"] = d;
        }
        if line.get("at").is_none_or(Value::is_null) {
            line["at"] = json!(idn_common::epoch::secs());
        }
        cut_line(&mut line);
        let mut g = self.inner.lock_ok();
        if let Some(p) = g.pending.take() {
            self.put(&mut g, p.line, p.repeats);
        }
        self.put(&mut g, line, 1);
    }

    /// A change by `who`: `action` (a command's name or path), its `detail` (redacted
    /// here), `error` if it wasn't done.
    pub fn record(&self, who: &Who, action: &str, detail: &Value, error: Option<&str>) {
        self.write(&who.user, &who.peer, &who.client, action, detail, error);
    }

    /// A change, its caller given as text.
    pub fn write(
        &self,
        user: &str,
        peer: &str,
        client: &str,
        action: &str,
        detail: &Value,
        error: Option<&str>,
    ) {
        let detail = detail_of(detail);
        let mut line = json!({
            "at": idn_common::epoch::secs(),
            "user": user,
            "peer": peer,
            "client": client,
            "action": action,
            "ok": error.is_none(),
            "error": error,
            "detail": detail,
        });
        cut_line(&mut line);
        let mut g = self.inner.lock_ok();
        if !self.join || error.is_some() {
            let p = g.pending.take();
            if let Some(p) = p {
                self.put(&mut g, p.line, p.repeats);
            }
            self.put(&mut g, line, 1);
            return;
        }
        let key = control_key(user, peer, client, action, &detail);
        let t = Instant::now();
        match &mut g.pending {
            Some(p) if p.key == key && t.duration_since(p.first) < LONGEST => {
                // The same control moving: the last value kept, the first time.
                let at = p.line["at"].clone();
                p.line = line;
                p.line["at"] = at;
                p.last = t;
                p.repeats += 1;
            }
            _ => {
                let before = g.pending.replace(Pending {
                    key,
                    line,
                    first: t,
                    last: t,
                    repeats: 1,
                });
                if let Some(p) = before {
                    self.put(&mut g, p.line, p.repeats);
                }
            }
        }
    }

    /// A joined line written once its control has been still for a second; the lines held
    /// tried again when they are due.
    fn flush_if_quiet(&self) {
        let mut g = self.inner.lock_ok();
        if g.held.due() {
            self.out(&mut g, &[]);
        }
        if g.pending
            .as_ref()
            .is_some_and(|p| p.last.elapsed() >= QUIET || p.first.elapsed() >= LONGEST)
            && let Some(p) = g.pending.take()
        {
            self.put(&mut g, p.line, p.repeats);
        }
    }

    /// Writes any line still being joined, and those held when they are due.
    pub fn flush(&self) {
        let mut g = self.inner.lock_ok();
        if let Some(p) = g.pending.take() {
            self.put(&mut g, p.line, p.repeats);
        }
        if g.held.due() {
            self.out(&mut g, &[]);
        }
    }

    /// One line out: to the file (trimmed now and then) and the newest in memory.
    fn put(&self, g: &mut Inner, mut line: Value, repeats: u64) {
        if repeats > 1 {
            line["repeats"] = json!(repeats);
        }
        self.out(g, std::slice::from_ref(&line));
        g.recent.put(line);
    }

    /// The lines held, then `lines`, to the sink, else the file; held when neither takes
    /// them. (They were lost, with a word in the log.)
    fn out(&self, g: &mut Inner, lines: &[Value]) {
        let sink = self.sink.lock_ok().clone();
        let said = g.held.write(lines, 1, |lines| {
            for l in lines {
                if sink.as_ref().is_some_and(|s| s.write(l)) {
                    continue;
                }
                if let Some(path) = &self.path {
                    append(path, std::slice::from_ref(l))?;
                }
            }
            Ok(())
        });
        if let Some(said) = said {
            self.log(&said);
        }
    }

    fn log(&self, said: &str) {
        let path = self.path.as_deref().unwrap_or(Path::new(""));
        idn_open_protocol::log::log(&format!("audit {}: {said}", path.display()));
    }

    /// The newest `n` lines, newest first.
    pub fn newest(&self, n: usize) -> Vec<Value> {
        self.flush();
        let sink = self.sink.lock_ok().clone();
        if let Some(lines) = sink.and_then(|s| s.newest(n)) {
            return lines;
        }
        if let Some(path) = &self.path {
            // (A file not there yet: nothing changed since it was made.)
            return std::fs::File::open(path)
                .and_then(|mut f| newest_in(&mut f, n))
                .unwrap_or_default();
        }
        let g = self.inner.lock_ok();
        g.recent.newest().take(n).cloned().collect()
    }

    /// The newest `n` lines numbered after `after`, newest first: the sink's (its lines
    /// carry their `seq`); without a sink, or one that doesn't number them, `after` 0 is
    /// [`newest`](Self::newest) and any other gives none (the file's lines have no
    /// numbers).
    pub fn newest_after(&self, after: u64, n: usize) -> Vec<Value> {
        if after == 0 {
            return self.newest(n);
        }
        self.flush();
        let sink = self.sink.lock_ok().clone();
        sink.and_then(|s| s.newest_after(after, n))
            .unwrap_or_default()
    }

    /// The place of the newest line written (for [`since`](Self::since)).
    pub fn seq(&self) -> u64 {
        self.inner.lock_ok().recent.seq()
    }

    /// The lines written after place `seq`, oldest first, and the place now (a push
    /// channel's `audit` topic).
    pub fn since(&self, seq: u64) -> (Vec<Value>, u64) {
        let g = self.inner.lock_ok();
        let out = g.recent.since(seq).map(|(_, v)| v.clone()).collect();
        (out, g.recent.seq())
    }
}

impl Drop for Audit {
    fn drop(&mut self) {
        self.flush();
        let mut g = self.inner.lock_ok();
        if !g.held.is_empty() {
            self.out(&mut g, &[]);
        }
        if !g.held.is_empty() {
            self.log(&format!(
                "the {} lines held in memory are lost",
                g.held.len()
            ));
        }
    }
}

/// Read of an audit's file at a time, from its end ([`newest_in`]).
const PAGE: u64 = 64 * 1024;

/// The newest `n` lines of the audit file `f`, newest first, read from its end a page at a
/// time and no further than they reach. (The whole file, 10 MB, was read for each look at
/// the last few.) What isn't a line of JSON is left out.
fn newest_in(f: &mut (impl Read + Seek), n: usize) -> std::io::Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut at = f.seek(SeekFrom::End(0))?;
    // The end of a line whose beginning is in an earlier page.
    let mut rest: Vec<u8> = Vec::new();
    while at > 0 && out.len() < n {
        let size = at.min(PAGE);
        at -= size;
        f.seek(SeekFrom::Start(at))?;
        let mut page = vec![0u8; size as usize];
        f.read_exact(&mut page)?;
        page.append(&mut rest);
        // Whole lines from here on.
        let whole = match at {
            0 => 0,
            _ => page
                .iter()
                .position(|b| *b == b'\n')
                .map_or(page.len(), |i| i + 1),
        };
        out.extend(
            page[whole..]
                .rsplit(|b| *b == b'\n')
                .filter_map(|l| serde_json::from_slice::<Value>(l).ok())
                .take(n - out.len()),
        );
        page.truncate(whole);
        rest = page;
    }
    Ok(out)
}

/// Held over every append to an audit file and its trim, by an [`Audit`] and by whoever
/// else keeps lines there ([`append`]).
static FILES: Mutex<()> = Mutex::new(());

/// Appends `lines` to the audit file `path`, trimmed when it has grown past its size; an
/// error: none of them is there (a line cut short may be, which every reader passes over).
/// One at a time with every other append and trim in the program: a line appended during a
/// trim was lost with the file it replaces (the Site Manager keeps the lines its store
/// didn't take in the audit's file from a thread of its own).
pub fn append(path: &Path, lines: &[Value]) -> std::io::Result<()> {
    let _one = FILES.lock_ok();
    // (Its length from the file just written, not looked up by its path again.)
    let len = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .and_then(|mut f| {
            let mut out = Vec::new();
            // (A line cut short, by a full disk, stays alone: the next one isn't glued to
            // it.)
            let before = f.seek(SeekFrom::End(0))?;
            if before > 0 {
                let mut last = [0u8; 1];
                f.seek(SeekFrom::End(-1))?;
                f.read_exact(&mut last)?;
                if last != *b"\n" {
                    out.push(b'\n');
                }
            }
            for l in lines {
                writeln!(out, "{l}")?;
            }
            // (Taken back, or the lines before the cut would be there twice once they are
            // written again.)
            f.write_all(&out).inspect_err(|_| {
                let _ = f.set_len(before);
            })?;
            Ok(f.metadata().map_or(0, |m| m.len()))
        })?;
    if len > (MAX as u64) * 200 {
        let _ = trim(path);
    }
    Ok(())
}

/// Drops lines older than two years, then all but the newest [`KEEP`] when over [`MAX`].
/// One that isn't a line of JSON goes too (one cut short, inside a character even).
pub fn trim(path: &Path) -> std::io::Result<()> {
    let text = std::fs::read(path)?;
    let cutoff = idn_common::epoch::secs().saturating_sub(DAYS * 86_400);
    let mut lines: Vec<&[u8]> = text
        .split(|b| *b == b'\n')
        .filter(|l| {
            serde_json::from_slice::<Value>(l)
                .ok()
                .and_then(|v| v["at"].as_u64())
                .is_some_and(|at| at >= cutoff)
        })
        .collect();
    if lines.len() > MAX {
        lines.drain(..lines.len() - KEEP);
    }
    // And by size: lines kept from older versions (or a sink's) may be long; without this
    // a file over the size that starts a trim would be rewritten at every line.
    let mut bytes: usize = lines.iter().map(|l| l.len() + 1).sum();
    let mut from = 0;
    while bytes > KEEP * 200 && from < lines.len() {
        bytes -= lines[from].len() + 1;
        from += 1;
    }
    lines.drain(..from);
    let mut out = lines.join(&b'\n');
    out.push(b'\n');
    // Whole or not at all (the lines are appended to it in place between trims).
    idn_common::fsutil::write(path, out)
}

/// `GET /api/v1/audit?n=` (newest first; 200 by default, 5000 at most).
pub fn answer(audit: &Audit, r: &super::Request) -> super::Response {
    let n = r
        .param("n")
        .and_then(|v| v.parse().ok())
        .unwrap_or(200usize)
        .min(5000);
    super::Response::json(Value::Array(audit.newest(n)).to_string())
        .with("Cache-Control", "no-store")
}

/// A push channel's `audit` topic: the lines written since `seen` as
/// `{"type": "audit", "entries": […]}` (none: nothing), `seen` moved on.
pub fn pushed(audit: &Audit, seen: &mut u64) -> Option<String> {
    let (lines, now) = audit.since(*seen);
    *seen = now;
    (!lines.is_empty()).then(|| json!({"type": "audit", "entries": lines}).to_string())
}

#[cfg(test)]
mod url_tests {
    /// A storage's sign-in never reaches an audit: an S3 remote's keys, a Drive client's
    /// secret, an rclone connection string, under any field name; what says where the
    /// copies go stays.
    #[test]
    fn a_storages_sign_in_is_left_out() {
        let v = serde_json::json!({
            "folder": "church",
            "remote": {"kind": "s3", "provider": "Minio", "bucket": "church-backup",
                "endpoint": "http://s3.example.invalid:9000", "region": "us-east-1",
                "access_key": "AKIAEXAMPLEKEY7890", "secret_key": "s3-secret-example-0123"},
            "drive": {"kind": "drive", "client_id": "id-1", "client_secret": "drive-secret-1",
                "folder": "Backups"},
            "robot": {"kind": "drive", "folder": "Backups",
                "service_account": "{\"type\": \"service_account\", \"client_email\": \"c@p.iam.gserviceaccount.com\", \"private_key\": \"sa-private-1\", \"token_uri\": \"https://oauth2.googleapis.com/token\"}"},
            "rclone": {"kind": "rclone", "fs": "sftp,host=h,user=u,pass=sftp-pass-1:backups"},
            "note": ":s3,provider=Other,access_key_id=AKIA2,secret_access_key=inline-secret-2:b",
            "plain": "a secret garden",
        });
        let text = super::detail_of(&v).to_string();
        for gone in [
            "AKIAEXAMPLEKEY7890",
            "s3-secret-example-0123",
            "drive-secret-1",
            "sftp-pass-1",
            "inline-secret-2",
            "AKIA2",
            "sa-private-1",
        ] {
            assert!(!text.contains(gone), "{gone} in {text}");
        }
        let r = super::redact(&v);
        assert_eq!(r["remote"]["bucket"], "church-backup");
        assert_eq!(r["remote"]["kind"], "s3");
        assert_eq!(r["remote"]["endpoint"], "http://s3.example.invalid:9000");
        assert_eq!(r["drive"]["folder"], "Backups");
        assert_eq!(r["robot"]["folder"], "Backups");
        assert_eq!(r["folder"], "church");
        assert_eq!(r["plain"], "a secret garden");
    }

    #[test]
    fn addresses_keep_only_their_host() {
        let v = serde_json::json!({
            "url": "rtmp://a.rtmp.youtube.com/live2/abcd-efgh-ijkl",
            "backup": "rtsp://admin:secret@10.0.0.5:554/stream?passphrase=x",
            "name": "Main",
        });
        let r = super::redact(&v);
        assert_eq!(r["url"], "rtmp://a.rtmp.youtube.com/…");
        assert_eq!(r["backup"], "rtsp://10.0.0.5:554/…");
        assert_eq!(r["name"], "Main");
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_large_detail_is_kept_as_its_size() {
        // Many keys: cut at 64.
        let many: serde_json::Map<String, Value> =
            (0..10_000).map(|i| (format!("k{i}"), json!(i))).collect();
        let d = super::detail_of(&Value::Object(many));
        assert_eq!(d.as_object().map(|o| o.len()), Some(64), "{d}");
        // Still over 4 KiB after that: kept as its size.
        let long: serde_json::Map<String, Value> = (0..64)
            .map(|i| (format!("k{i}"), json!("x".repeat(190))))
            .collect();
        let d = super::detail_of(&Value::Object(long));
        assert_eq!(d["cut"], true, "{d}");
        let small = super::detail_of(&json!({"a": 1, "password": "x"}));
        assert_eq!(small, json!({"a": 1, "password": "…"}));
        let share = super::redact(&json!({"remote": {"kind": "smb", "pass": "hunter2"}}));
        assert_eq!(share, json!({"remote": {"kind": "smb", "pass": "…"}}));
        let mut deep = json!(1);
        for _ in 0..20 {
            deep = json!({ "d": deep });
        }
        assert!(super::redact(&deep).to_string().len() < 200);
    }
    use super::*;

    #[test]
    fn lines_say_who_did_what_without_secrets() {
        let d = idn_common::testing::TempDir::new("audit-lines");
        let a = Audit::new(Some(d.path()));
        a.write(
            "sam",
            "10.0.0.5",
            "ExampleApp",
            "/api/v1/node",
            &json!({"lan_password": "door", "x": 1,
                "machine": {"panel_pin": "4321"}, "admin_code": "777777", "code": "482 913"}),
            None,
        );
        a.write("", "10.0.0.6", "", "login", &json!({}), Some("wrong"));
        let l = a.newest(10);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0]["ok"], false);
        assert_eq!(l[1]["detail"]["lan_password"], "…");
        // Named as secrets: the panel's PIN, an admin code.
        assert_eq!(l[1]["detail"]["machine"]["panel_pin"], "…");
        assert_eq!(l[1]["detail"]["admin_code"], "…");
        assert_eq!(l[1]["detail"]["code"], "…");
        assert_eq!(l[1]["detail"]["x"], 1);
        assert_eq!(l[1]["client"], "ExampleApp");
        let (since, seq) = a.since(0);
        assert_eq!((since.len(), seq), (2, 2));
        assert!(a.since(seq).0.is_empty());
    }

    /// A line's text fields are cut: one name of megabytes isn't a line of megabytes.
    #[test]
    fn a_long_name_is_cut_in_its_line() {
        let a = Audit::new(None);
        let long = "é".repeat(1 << 20);
        a.write_line(json!({"user": long, "action": long, "detail": {}}));
        a.write(&long, &long, &long, "route", &json!({}), Some(&long));
        for l in a.newest(10) {
            assert!(l.to_string().len() < 8 << 10, "{}", l.to_string().len());
            assert!(l["user"].as_str().unwrap().ends_with('…'));
        }
        a.write_line(json!({"user": "sam", "action": "chat"}));
        assert_eq!(a.newest(1)[0]["user"], "sam", "a usual one as it is");
    }

    /// The newest lines are read from the file's end, across its pages, whatever a line's
    /// length; one that isn't JSON is left out.
    #[test]
    fn the_newest_lines_are_read_from_the_end() {
        let mut text = String::new();
        for i in 0..3000 {
            let pad = "x".repeat(i % 97);
            text += &format!("{}\n", json!({"i": i, "pad": pad}));
            if i == 2990 {
                text += "half a li\n\n";
            }
        }
        assert!(text.len() as u64 > 2 * PAGE);
        let long = json!({"i": 3000, "pad": "y".repeat(3 * PAGE as usize)});
        text += &format!("{long}\n");
        let ids = |n: usize| -> Vec<u64> {
            let l = newest_in(&mut std::io::Cursor::new(text.as_bytes()), n).unwrap();
            l.iter().filter_map(|v| v["i"].as_u64()).collect()
        };
        assert_eq!(ids(0), [0u64; 0]);
        assert_eq!(ids(3), [3000, 2999, 2998]);
        let all: Vec<u64> = (0..=3000).rev().collect();
        assert_eq!(ids(20), all[..20]);
        assert_eq!(ids(10_000), all);
        // Read no further than asked.
        let mut f = std::io::Cursor::new(text.as_bytes());
        newest_in(&mut f, 1).unwrap();
        assert!(f.position() > 0);
        assert!(
            newest_in(&mut std::io::Cursor::new(b""), 5)
                .unwrap()
                .is_empty()
        );
    }

    /// With a sink (the Site Manager's store), the lines go there and are read from there,
    /// not the file; a sink that takes none (gone) leaves them to the file again.
    #[test]
    fn a_sink_takes_the_lines_instead_of_the_file() {
        use idn_common::sync::LockOk as _;
        #[derive(Default)]
        struct Table {
            lines: Mutex<Vec<Value>>,
            gone: std::sync::atomic::AtomicBool,
        }
        impl Sink for Table {
            fn write(&self, line: &Value) -> bool {
                if self.gone.load(std::sync::atomic::Ordering::Relaxed) {
                    return false;
                }
                self.lines.lock_ok().push(line.clone());
                true
            }
            fn newest(&self, n: usize) -> Option<Vec<Value>> {
                if self.gone.load(std::sync::atomic::Ordering::Relaxed) {
                    return None;
                }
                Some(self.lines.lock_ok().iter().rev().take(n).cloned().collect())
            }
        }
        let d = idn_common::testing::TempDir::new("audit-sink");
        let a = Audit::new(Some(d.path()));
        let t = Arc::new(Table::default());
        a.set_sink(t.clone());
        assert!(a.has_sink());
        a.write(
            "sam",
            "10.0.0.5",
            "",
            "route",
            &json!({"password": "x"}),
            None,
        );
        a.write_line(json!({
            "user": "dispatch",
            "machine": "batch-1",
            "action": "chat",
            "detail": {"token": "t"},
        }));
        assert!(!d.join(FILE).exists(), "nothing in the file");
        let l = a.newest(10);
        assert_eq!(l.len(), 2);
        assert_eq!(
            (l[0]["machine"].as_str(), l[0]["detail"]["token"].as_str()),
            (Some("batch-1"), Some("…"))
        );
        assert!(l[0]["at"].as_u64().is_some());
        assert_eq!(l[1]["detail"]["password"], "…");
        assert_eq!(a.since(0).0.len(), 2, "the push channel's lines too");
        t.gone.store(true, std::sync::atomic::Ordering::Relaxed);
        a.write("sam", "", "", "logout", &json!({}), None);
        assert_eq!(a.newest(10).len(), 1, "the file's");
    }

    /// Lines neither the sink nor the file takes are held, and written in their order with
    /// the first line that can be written again.
    #[test]
    fn lines_that_can_be_written_nowhere_are_held() {
        struct Full;
        impl Sink for Full {
            fn write(&self, _: &Value) -> bool {
                false
            }
            fn newest(&self, _: usize) -> Option<Vec<Value>> {
                None
            }
        }
        let d = idn_common::testing::TempDir::new("audit-held");
        let a = Audit::new(Some(d.path()));
        a.set_sink(Arc::new(Full));
        // (A folder in the file's place: no append works.)
        std::fs::create_dir(d.join(FILE)).unwrap();
        assert!(append(&d.join(FILE), &[json!({"at": 1})]).is_err());
        a.write("sam", "", "", "revoke_failed", &json!({}), Some("full"));
        a.write("sam", "", "", "second", &json!({}), None);
        assert_eq!(a.inner.lock_ok().held.len(), 2);
        assert_eq!(a.since(0).0.len(), 2);
        std::fs::remove_dir(d.join(FILE)).unwrap();
        a.write("sam", "", "", "third", &json!({}), None);
        assert!(a.inner.lock_ok().held.is_empty());
        let actions: Vec<_> = a.newest(10).iter().map(|l| l["action"].clone()).collect();
        assert_eq!(actions, ["third", "second", "revoke_failed"]);
    }

    /// What is held is bounded, and the log is told of its beginning, the first loss and its
    /// end, not of every line.
    #[test]
    fn what_is_held_is_bounded_and_said_once() {
        let mut held = Held::default();
        let full = |_: &[Value]| Err(std::io::Error::other("no room"));
        let said = held.write(&[json!(0)], 10, full).unwrap();
        assert!(said.contains("no room") && said.contains("held"), "{said}");
        assert!(!held.due() && held.wait().is_some());
        for i in 1..HELD_MAX {
            assert_eq!(held.write(&[json!(i)], 10, full), None);
        }
        let said = held.write(&[json!("a"), json!("b")], 10, full).unwrap();
        assert!(said.contains("lost"), "{said}");
        assert_eq!(held.write(&[json!("c")], 10, full), None);
        assert_eq!(held.len(), HELD_MAX);
        let mut got = Vec::new();
        let said = held.write(&[json!("new")], 10, |l| {
            assert!(l.len() <= 10);
            got.extend_from_slice(l);
            Ok(())
        });
        let said = said.unwrap();
        assert!(
            said.contains("1000 lines") && said.contains("3 after"),
            "{said}"
        );
        let want: Vec<Value> = (0..HELD_MAX)
            .map(|i| json!(i))
            .chain([json!("new")])
            .collect();
        assert_eq!(got, want);
        assert!(held.is_empty() && held.wait().is_none());
        assert_eq!(held.write(&[json!(1)], 10, |_| Ok(())), None);
    }

    /// A line cut inside a character (a full disk) stops neither the lines after it nor
    /// the trim.
    #[test]
    fn a_line_cut_short_is_left_alone_and_trimmed() {
        let dir = idn_common::testing::TempDir::new("audit-cut");
        let path = dir.join("audit.jsonl");
        let line = |n: u64| json!({"at": idn_common::epoch::secs(), "n": n, "who": "Zoë"});
        append(&path, &[line(1)]).unwrap();
        let whole = line(2).to_string();
        let cut = &whole.as_bytes()[..whole.find('ë').unwrap() + 1];
        let mut file = std::fs::read(&path).unwrap();
        file.extend_from_slice(cut);
        std::fs::write(&path, file).unwrap();
        append(&path, &[line(3), line(4)]).unwrap();
        let read = || newest_in(&mut std::fs::File::open(&path).unwrap(), 10).unwrap();
        let numbers = |l: Vec<Value>| l.iter().map(|v| v["n"].as_u64()).collect::<Vec<_>>();
        assert_eq!(numbers(read()), [Some(4), Some(3), Some(1)]);
        trim(&path).unwrap();
        assert_eq!(numbers(read()), [Some(4), Some(3), Some(1)]);
        assert!(std::fs::read_to_string(&path).is_ok());
    }

    /// A fader dragged is one line (its last value), another control or caller its own.
    #[test]
    fn an_engines_continuous_moves_are_one_line() {
        let a = Audit::for_engine(None);
        for v in 0..50 {
            a.write(
                "alice",
                "10.0.0.7",
                "",
                "channel",
                &json!({"n": 1, "fader": -(v as f64)}),
                None,
            );
        }
        a.write(
            "alice",
            "10.0.0.7",
            "",
            "channel",
            &json!({"n": 2, "fader": -3.0}),
            None,
        );
        a.write(
            "alice",
            "10.0.0.7",
            "",
            "channel",
            &json!({"n": 2, "mute": true}),
            None,
        );
        a.write(
            "alice",
            "10.0.0.7",
            "",
            "channel",
            &json!({"n": 2, "mute": false}),
            None,
        );
        let l = a.newest(10);
        assert_eq!(l.len(), 4, "{l:?}");
        assert_eq!(l[3]["detail"]["fader"], -49.0);
        assert_eq!(l[3]["repeats"], 50);
        assert!(l[2].get("repeats").is_none());
        // Written by itself once still.
        a.write("bob", "", "", "cut", &json!({}), None);
        idn_common::testing::wait_for(
            "the last line written once still",
            Duration::from_secs(5),
            || a.since(0).0.len() == 5,
        );
    }
}
