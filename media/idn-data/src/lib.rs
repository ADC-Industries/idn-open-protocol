//! IDN Data (spec/extensions/idn-roadmap.md R.22, idn-data.md): a program of its own,
//! which the IDN Node runs as a service, that fetches things for the site. Data feeds
//! ([`feeds`]: a Google Sheet, CSV, JSON, XML or RSS, each read every so often) go out as
//! text-only sources ([`idn_open_protocol::text`]) that the switcher's titles and anything
//! else take by name. Video downloads ([`downloads`]) go through yt-dlp ([`ytdlp`]) into
//! the media folder.

use idn_common::code::Refusal;
use idn_common::fsutil::{Unread, read_or_busy};
use idn_common::sync::LockOk as _;
pub mod downloads;
mod gate;
/// The feeds' reading and formats, shared with the switcher's titles ([`idn_feeds`]).
pub use idn_feeds as feeds;
pub mod library;
pub mod program;
pub mod ytdlp;

use feeds::Format;
use idn_open_protocol::api::Publisher;
use idn_open_protocol::text::{DataMessage, TextSource};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The file the feeds are kept in, in the state directory.
pub const FEEDS_FILE: &str = "feeds.json";
/// Each feed's last good rows, kept beside [`FEEDS_FILE`]: after a restart a feed whose
/// address is down still has them (it had none).
pub const ROWS_FILE: &str = "feed-rows.json";
/// The most feeds.
pub const MAX_FEEDS: usize = 64;

/// A feed as set: its name, where it is read from, how, and how often.
#[derive(Debug, Clone, PartialEq)]
pub struct Feed {
    /// What it is called; its source is "HOST (Data: NAME)".
    pub name: String,
    /// A file on this machine or an `http(s)://` address (a Google Sheets link works).
    pub from: String,
    pub format: Format,
    /// Seconds between reads (5–86400, default 30).
    pub every: f32,
}

impl Feed {
    /// From the API's JSON: `{"name", "from", "format", "every"}`.
    pub fn from_json(v: &Value) -> Result<Feed, String> {
        let name = v["name"].as_str().unwrap_or("").trim();
        if name.is_empty()
            || name.chars().count() > 60
            || name.chars().any(|c| c.is_control() || "()\"".contains(c))
        {
            return Err("feed name: 1 to 60 characters, no brackets or quotes".into());
        }
        let from = v["from"].as_str().unwrap_or("").trim();
        if from.is_empty() {
            return Err("feed from: a file or an address".into());
        }
        let format = match &v["format"] {
            Value::Null => Format::Auto,
            f => Format::from_name(f.as_str().unwrap_or(""))
                .ok_or("feed format: auto, csv, tsv, json or xml")?,
        };
        let every = match &v["every"] {
            Value::Null => 30.0,
            x => x
                .as_f64()
                .filter(|x| x.is_finite())
                .ok_or("feed every: seconds")?
                .clamp(5.0, 86_400.0) as f32,
        };
        Ok(Feed {
            name: name.to_owned(),
            from: from.to_owned(),
            format,
            every,
        })
    }

    pub fn to_json(&self) -> Value {
        json!({"name": self.name, "from": self.from, "format": self.format.name(),
               "every": self.every})
    }

    /// Its source's own name (the network shows "HOST (Data: NAME)").
    pub fn source_name(&self) -> String {
        format!("Data: {}", self.name)
    }
}

/// Whether a feed's address may be on this machine (`--local-feeds`). Off by default: a
/// client of the API (a site token from the network among them) could otherwise have
/// this service read this machine's own web APIs, which trust local callers, and see the
/// answer in a preview.
pub static LOCAL_FEEDS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How a feed is read: an address (and each redirect) never on this machine, nor a
/// link-local one, unless [`LOCAL_FEEDS`].
fn read_options() -> feeds::ReadOptions {
    let mut o = feeds::ReadOptions::default();
    if !LOCAL_FEEDS.load(Ordering::Relaxed) {
        o.web = o.web.allowing(feeds::elsewhere);
    }
    o
}

/// Reads `from` once, as a feed would: its rows as a message (for trying an address
/// before adding it).
pub fn preview(from: &str, format: Format) -> Result<DataMessage, String> {
    let (rows, columns) =
        feeds::read_table_with(from, format, &read_options()).map_err(|e| e.to_string())?;
    let mut m = DataMessage::rows_in_order(rows, &columns);
    m.read_at = now_text();
    Ok(m)
}

fn now_text() -> String {
    idn_open_protocol::localtime::now().text()
}

struct Running {
    feed: Feed,
    source: TextSource,
    /// The last message sent (rows, error).
    last: Option<DataMessage>,
    read_at: Option<Instant>,
    reading: bool,
}

struct Inner {
    publisher: Publisher,
    dir: Option<PathBuf>,
    feeds: Mutex<Vec<Running>>,
    /// Whether [`FEEDS_FILE`] couldn't be read: the feeds in it aren't in `feeds` then.
    /// Taken before the other two.
    unread: Mutex<Unread>,
    /// Held over a save of [`FEEDS_FILE`] or [`ROWS_FILE`], from the list read to the file
    /// written: two at once could write the older list last. Taken
    /// before `feeds`.
    saving: Mutex<()>,
    version: Arc<idn_common::sync::Version>,
    stop: AtomicBool,
    reads: AtomicU64,
}

/// The feeds, each read when due and sent as its source; kept in [`FEEDS_FILE`].
/// Stopped when dropped.
pub struct Feeds {
    inner: Arc<Inner>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Feeds {
    /// Starts the feeds kept in `dir` (none: none kept), as sources of `publisher`.
    pub fn start(publisher: Publisher, dir: Option<PathBuf>) -> std::io::Result<Feeds> {
        Self::start_with(publisher, dir, Arc::new(idn_common::sync::Version::at(1)))
    }

    /// [`start`](Self::start), changes counted on `version` (shared with the downloads,
    /// so one wait hears both; refactor 2026-12-02).
    pub fn start_with(
        publisher: Publisher,
        dir: Option<PathBuf>,
        version: Arc<idn_common::sync::Version>,
    ) -> std::io::Result<Feeds> {
        let inner = Arc::new(Inner {
            publisher,
            dir,
            feeds: Mutex::new(Vec::new()),
            unread: Mutex::default(),
            saving: Mutex::new(()),
            version,
            stop: AtomicBool::new(false),
            reads: AtomicU64::new(0),
        });
        let (kept, unread) = Unread::start(kept_feeds(&inner));
        *inner.unread.lock_ok() = unread;
        take_up(&inner, kept);
        let thread = {
            let inner = inner.clone();
            std::thread::Builder::new()
                .name("idn-data-feeds".into())
                .spawn(move || tick(&inner))?
        };
        Ok(Feeds {
            inner,
            thread: Some(thread),
        })
    }

    /// Adds a feed (a name not in use).
    pub fn add(&self, f: Feed) -> Result<(), Refusal> {
        known(&self.inner)?;
        Ok(add(&self.inner, f, true)?)
    }

    /// Changes feed `name` to `f` (renamed: its source too).
    pub fn set(&self, name: &str, f: Feed) -> Result<(), Refusal> {
        known(&self.inner)?;
        {
            let mut list = self.inner.feeds.lock_ok();
            let k = list
                .iter()
                .position(|r| r.feed.name == name)
                .ok_or_else(|| format!("no feed {name:?}"))?;
            if f.name != name && list.iter().any(|r| r.feed.name == f.name) {
                return Err(format!("there is a feed {:?} already", f.name).into());
            }
            if f.name == name {
                let r = &mut list[k];
                r.feed = f;
                r.read_at = None;
            } else {
                let source = TextSource::new(&self.inner.publisher, &f.source_name())
                    .map_err(|e| e.to_string())?;
                list[k] = Running {
                    feed: f,
                    source,
                    last: None,
                    read_at: None,
                    reading: false,
                };
            }
        }
        changed(&self.inner, true);
        Ok(())
    }

    /// Removes feed `name` (its source goes).
    pub fn remove(&self, name: &str) -> Result<(), Refusal> {
        known(&self.inner)?;
        {
            let mut list = self.inner.feeds.lock_ok();
            let n = list.len();
            list.retain(|r| r.feed.name != name);
            if list.len() == n {
                return Err(format!("no feed {name:?}").into());
            }
        }
        changed(&self.inner, true);
        Ok(())
    }

    /// Reads feed `name` again soon, whatever its time.
    pub fn read_now(&self, name: &str) -> Result<(), String> {
        let mut list = self.inner.feeds.lock_ok();
        let r = list
            .iter_mut()
            .find(|r| r.feed.name == name)
            .ok_or(format!("no feed {name:?}"))?;
        r.read_at = None;
        Ok(())
    }

    /// The feeds and how each is doing: `{"feeds": [{name, from, format, every, source,
    /// port, receivers, reading, rows, columns, total, read_at, error, sample}]}`
    /// (sample: the first rows). `from` whole, for who may change the feeds; for anyone else
    /// [`state_to_read`](Self::state_to_read).
    pub fn state(&self) -> Value {
        let list = self.inner.feeds.lock_ok();
        json!({
            "feeds": list.iter().map(|r| {
                let mut v = r.feed.to_json();
                v["source"] = json!(r.source.output().name());
                v["port"] = json!(r.source.output().port());
                v["receivers"] = json!(r.source.output().receivers());
                v["reading"] = json!(r.reading);
                if let Some(m) = &r.last {
                    v["rows"] = json!(m.rows.len());
                    v["total"] = json!(m.total);
                    v["columns"] = json!(m.columns);
                    v["read_at"] = json!(m.read_at);
                    v["error"] = json!(m.error);
                    v["sample"] = json!(m.rows.iter().take(5).collect::<Vec<_>>());
                }
                v
            }).collect::<Vec<_>>(),
        })
    }

    /// [`state`](Self::state) for a caller that may only read: each `from` that is an address
    /// by its scheme and host alone, as errors and the audit name one (a sheet's id, a key or
    /// a token may be in the rest).
    pub fn state_to_read(&self) -> Value {
        let mut s = self.state();
        for f in s["feeds"].as_array_mut().into_iter().flatten() {
            if let Some(from) = f["from"].as_str().map(idn_common::text::url_host_only) {
                f["from"] = json!(from);
            }
        }
        s
    }

    /// The state's version: it goes up with every change (for long polling).
    pub fn version(&self) -> u64 {
        self.inner.version.current()
    }

    /// Waits up to `timeout` for the version to pass `after`.
    pub fn wait_change(&self, after: u64, timeout: Duration) {
        self.inner.version.wait_past(after, timeout);
    }
}

impl Drop for Feeds {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The feeds kept in [`FEEDS_FILE`] (`None`: none yet). The error: it can't be read now.
fn kept_feeds(inner: &Inner) -> Result<Option<Vec<Value>>, Refusal> {
    let Some(d) = &inner.dir else { return Ok(None) };
    read_or_busy(
        &d.join(FEEDS_FILE),
        |e| idn_open_protocol::log::log(&format!("data: {e}")),
        |b| serde_json::from_slice(b).ok(),
    )
}

/// Before a change of the feeds: [`FEEDS_FILE`] read again if it couldn't be; refused while
/// it can't be (the list saved with only the change would replace every feed kept).
fn known(inner: &Arc<Inner>) -> Result<(), Refusal> {
    // (Held until they are all taken up: a change between would save only some.)
    let mut unread = inner.unread.lock_ok();
    if let Some(kept) = unread.again(|| kept_feeds(inner))? {
        take_up(inner, kept);
    }
    Ok(())
}

/// The feeds `kept` in the file started, each with its last good rows.
fn take_up(inner: &Arc<Inner>, kept: Vec<Value>) {
    if kept.is_empty() {
        return;
    }
    // (Only what a feed shows until its first read: one that can't be read costs nothing.)
    let rows: Value = inner
        .dir
        .as_ref()
        .and_then(|d| {
            idn_common::fsutil::load_json(&d.join(ROWS_FILE)).unwrap_or_else(|e| {
                idn_open_protocol::log::log(&format!("data: {e}"));
                None
            })
        })
        .unwrap_or_default();
    for v in kept {
        match Feed::from_json(&v) {
            Ok(f) => {
                let name = f.name.clone();
                if let Err(e) = add(inner, f, false) {
                    idn_open_protocol::log::log(&format!("idn-data: kept feed: {e}"));
                } else if let Some(m) = kept_rows(&rows[&name]) {
                    // Sent at once; the first read replaces them, or adds its error.
                    let mut list = inner.feeds.lock_ok();
                    if let Some(r) = list.iter_mut().find(|r| r.feed.name == name) {
                        r.source.send_data(&m);
                        r.last = Some(m);
                    }
                }
            }
            Err(e) => idn_open_protocol::log::log(&format!("idn-data: kept feed: {e}")),
        }
    }
}

fn add(inner: &Arc<Inner>, f: Feed, save: bool) -> Result<(), String> {
    {
        let mut list = inner.feeds.lock_ok();
        if list.iter().any(|r| r.feed.name == f.name) {
            return Err(format!("there is a feed {:?} already", f.name));
        }
        if list.len() >= MAX_FEEDS {
            return Err(format!("at most {MAX_FEEDS} feeds"));
        }
        let source =
            TextSource::new(&inner.publisher, &f.source_name()).map_err(|e| e.to_string())?;
        list.push(Running {
            feed: f,
            source,
            last: None,
            read_at: None,
            reading: false,
        });
    }
    changed(inner, save);
    Ok(())
}

/// A feed's rows as kept in [`ROWS_FILE`].
fn kept_rows(v: &Value) -> Option<DataMessage> {
    let rows: Vec<feeds::Row> = serde_json::from_value(v.get("rows")?.clone()).ok()?;
    let columns: Vec<String> = serde_json::from_value(v["columns"].clone()).unwrap_or_default();
    let mut m = DataMessage::rows_in_order(rows, &columns);
    m.read_at = v["read_at"].as_str().unwrap_or("").to_owned();
    Some(m)
}

/// Writes every feed's last good rows to [`ROWS_FILE`]. Called without the feeds lock:
/// the rows are taken under it, the file written after it (the feeds' state and changes
/// didn't wait for the disk).
fn save_rows(inner: &Inner) {
    let Some(d) = &inner.dir else { return };
    // Taken before the feeds: the rows read and written in turn, the newest last.
    let _saving = inner.saving.lock_ok();
    let all: serde_json::Map<String, Value> = inner
        .feeds
        .lock_ok()
        .iter()
        .filter_map(|r| {
            let m = r.last.as_ref().filter(|m| !m.rows.is_empty())?;
            Some((
                r.feed.name.clone(),
                json!({"rows": m.rows, "columns": m.columns, "read_at": m.read_at}),
            ))
        })
        .collect();
    let _ = std::fs::create_dir_all(d);
    let _ = idn_common::fsutil::write_atomic(
        &d.join(ROWS_FILE),
        &serde_json::to_vec(&all).unwrap_or_default(),
    );
}

/// The state moved on; with `save`, the feeds are written to their file.
fn changed(inner: &Inner, save: bool) {
    if save && let Some(d) = &inner.dir {
        let _saving = inner.saving.lock_ok();
        let list: Vec<Value> = inner
            .feeds
            .lock_ok()
            .iter()
            .map(|r| r.feed.to_json())
            .collect();
        // (Synced: a power cut could leave the renamed file empty.)
        let _ = std::fs::create_dir_all(d);
        let _ = idn_common::fsutil::write_atomic(
            &d.join(FEEDS_FILE),
            &serde_json::to_vec_pretty(&list).unwrap_or_default(),
        );
    }
    inner.version.bump();
}

/// Starts a read of each feed that is due, each on a thread of its own (a slow address
/// holds up only itself); a read whose rows or error changed is sent.
fn tick(inner: &Arc<Inner>) {
    while !inner.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        {
            let mut unread = inner.unread.lock_ok();
            if let Some(kept) = unread.look(|| kept_feeds(inner)) {
                take_up(inner, kept);
            }
        }
        let due: Vec<Feed> = {
            let mut list = inner.feeds.lock_ok();
            list.iter_mut()
                .filter(|r| {
                    !r.reading
                        && r.read_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs_f32(r.feed.every))
                })
                .map(|r| {
                    r.reading = true;
                    r.feed.clone()
                })
                .collect()
        };
        for f in due {
            let inner = inner.clone();
            std::thread::spawn(move || {
                let read = feeds::read_table_with(&f.from, f.format, &read_options())
                    .map_err(|e| e.to_string());
                inner.reads.fetch_add(1, Ordering::Relaxed);
                let mut list = inner.feeds.lock_ok();
                // Unless it was changed or removed while it was read: then the feed of that
                // name is free to be read again (it stayed `reading` for good, its titles
                // frozen).
                let Some(r) = list.iter_mut().find(|r| r.feed == f) else {
                    if let Some(r) = list.iter_mut().find(|r| r.feed.name == f.name) {
                        r.reading = false;
                        r.read_at = None;
                    }
                    drop(list);
                    return;
                };
                r.reading = false;
                r.read_at = Some(Instant::now());
                let mut m = match read {
                    Ok((rows, columns)) => DataMessage::rows_in_order(rows, &columns),
                    Err(e) => {
                        // The last good rows stay, with why this read failed.
                        let mut m = r.last.clone().unwrap_or_default();
                        m.error = Some(e);
                        m
                    }
                };
                let same = r.last.as_ref().is_some_and(|l| {
                    l.rows == m.rows && l.columns == m.columns && l.error == m.error
                });
                m.read_at = now_text();
                let good = m.error.is_none();
                if !same {
                    r.source.send_data(&m);
                }
                r.last = Some(m);
                drop(list);
                if !same && good {
                    save_rows(&inner);
                }
                changed(&inner, false);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds whose file can't be read (a folder in its place) are not saved over: a change
    /// is refused as busy, and made once the file can be read, beside those it holds.
    #[test]
    fn feeds_that_cant_be_read_are_not_saved_over() {
        use idn_common::code::Code;
        let dir = idn_common::testing::TempDir::new("data-feeds-unread");
        let file = dir.join(FEEDS_FILE);
        std::fs::create_dir(&file).unwrap();
        let publisher = Publisher::new(idn_open_protocol::api::PublisherConfig {
            mdns: Some(false),
            link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
            ..Default::default()
        })
        .unwrap();
        let feeds = Feeds::start(publisher, Some(dir.to_path_buf())).unwrap();
        let feed = |name: &str| {
            let from = dir.join("none.csv").display().to_string();
            Feed::from_json(&json!({"name": name, "from": from})).unwrap()
        };
        assert_eq!(feeds.add(feed("New")).unwrap_err().code, Code::Busy);
        assert_eq!(feeds.remove("Kept").unwrap_err().code, Code::Busy);
        assert!(file.is_dir());

        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, json!([feed("Kept").to_json()]).to_string()).unwrap();
        feeds.add(feed("New")).unwrap();
        let saved: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let names: Vec<&str> = saved.iter().filter_map(|f| f["name"].as_str()).collect();
        assert_eq!(names, ["Kept", "New"]);
    }

    #[test]
    fn feeds_are_checked() {
        let f = Feed::from_json(&json!({"name": "Scores", "from": "https://x/y.csv"})).unwrap();
        assert_eq!((f.format, f.every), (Format::Auto, 30.0));
        assert_eq!(f.source_name(), "Data: Scores");
        assert_eq!(Feed::from_json(&f.to_json()).unwrap(), f);
        let every = Feed::from_json(&json!({"name": "A", "from": "f.csv", "every": 1})).unwrap();
        assert_eq!(every.every, 5.0);
        for bad in [
            json!({"name": "", "from": "f.csv"}),
            json!({"name": "A (b)", "from": "f.csv"}),
            json!({"name": "A", "from": ""}),
            json!({"name": "A", "from": "f.csv", "format": "pdf"}),
        ] {
            assert!(Feed::from_json(&bad).is_err(), "{bad}");
        }
    }
}
