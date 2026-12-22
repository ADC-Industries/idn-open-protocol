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

use super::auth::Who;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::Write as _;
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
/// A continuous move's line is written once its control is still this long…
const QUIET: Duration = Duration::from_secs(1);
/// …or after this long at most.
const LONGEST: Duration = Duration::from_secs(10);

/// Body fields never written to an audit.
pub const SECRET: &[&str] = &[
    "password",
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

/// `scheme://host[:port]/…` of an address: no user, password, path or query.
fn url_host_only(s: &str) -> String {
    let Some((scheme, rest)) = s.split_once("://") else {
        return s.to_owned();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let more = rest.len() > authority.len() || authority.contains('@');
    let scheme: String = scheme.chars().take(16).collect();
    let host: String = host.chars().take(200).collect();
    format!("{scheme}://{host}{}", if more { "/…" } else { "" })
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

struct Pending {
    key: String,
    line: Value,
    first: Instant,
    last: Instant,
    repeats: u64,
}

#[derive(Default)]
struct Inner {
    /// Lines written, counted (the push channel's place).
    seq: u64,
    recent: VecDeque<(u64, Value)>,
    pending: Option<Pending>,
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
        let line = json!({
            "at": idn_common::epoch::secs(),
            "user": user,
            "peer": peer,
            "client": client,
            "action": action,
            "ok": error.is_none(),
            "error": error,
            "detail": detail,
        });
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

    /// A joined line written once its control has been still for a second.
    fn flush_if_quiet(&self) {
        let mut g = self.inner.lock_ok();
        if g.pending
            .as_ref()
            .is_some_and(|p| p.last.elapsed() >= QUIET || p.first.elapsed() >= LONGEST)
            && let Some(p) = g.pending.take()
        {
            self.put(&mut g, p.line, p.repeats);
        }
    }

    /// Writes any line still being joined.
    pub fn flush(&self) {
        let mut g = self.inner.lock_ok();
        if let Some(p) = g.pending.take() {
            self.put(&mut g, p.line, p.repeats);
        }
    }

    /// One line out: to the file (trimmed now and then) and the newest in memory.
    fn put(&self, g: &mut Inner, mut line: Value, repeats: u64) {
        if repeats > 1 {
            line["repeats"] = json!(repeats);
        }
        let sink = self.sink.lock_ok().clone();
        let taken = sink.is_some_and(|s| s.write(&line));
        if !taken && let Some(path) = &self.path {
            append(path, std::slice::from_ref(&line));
        }
        g.seq += 1;
        let seq = g.seq;
        g.recent.push_back((seq, line));
        while g.recent.len() > RECENT {
            g.recent.pop_front();
        }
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
            let text = std::fs::read_to_string(path).unwrap_or_default();
            return text
                .lines()
                .rev()
                .filter_map(|l| serde_json::from_str(l).ok())
                .take(n)
                .collect();
        }
        let g = self.inner.lock_ok();
        g.recent
            .iter()
            .rev()
            .take(n)
            .map(|(_, v)| v.clone())
            .collect()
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
        self.inner.lock_ok().seq
    }

    /// The lines written after place `seq`, oldest first, and the place now (a push
    /// channel's `audit` topic).
    pub fn since(&self, seq: u64) -> (Vec<Value>, u64) {
        let g = self.inner.lock_ok();
        let out = g
            .recent
            .iter()
            .filter(|(s, _)| *s > seq)
            .map(|(_, v)| v.clone())
            .collect();
        (out, g.seq)
    }
}

impl Drop for Audit {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Held over every append to an audit file and its trim, by an [`Audit`] and by whoever
/// else keeps lines there ([`append`]).
static FILES: Mutex<()> = Mutex::new(());

/// Appends `lines` to the audit file `path` (an error logged), trimmed when it has grown
/// past its size. One at a time with every other append and trim in the program: a line
/// appended during a trim was lost with the file it replaces (the Site Manager keeps the
/// lines its store didn't take in the audit's file from a thread of its own).
pub fn append(path: &Path, lines: &[Value]) {
    let _one = FILES.lock_ok();
    // (Its length from the file just written, not looked up by its path again.)
    let r = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| {
            for l in lines {
                writeln!(f, "{l}")?;
            }
            Ok(f.metadata().map_or(0, |m| m.len()))
        });
    match r {
        Err(e) => idn_open_protocol::log::log(&format!("audit {}: {e}", path.display())),
        Ok(len) if len > (MAX as u64) * 200 => {
            let _ = trim(path);
        }
        Ok(_) => {}
    }
}

/// Drops lines older than two years, then all but the newest [`KEEP`] when over [`MAX`].
pub fn trim(path: &Path) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let cutoff = idn_common::epoch::secs().saturating_sub(DAYS * 86_400);
    let mut lines: Vec<&str> = text
        .lines()
        .filter(|l| {
            serde_json::from_str::<Value>(l)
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
    let mut out = lines.join("\n");
    out.push('\n');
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
        assert_eq!(super::url_host_only("http://host"), "http://host");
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
