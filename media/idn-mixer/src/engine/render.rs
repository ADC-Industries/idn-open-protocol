//! Exports (§M.33): an offline desk runs a recording through its channels as fast as the
//! machine allows, with no clock, and writes what was asked for (the main mix, mix
//! buses, stems, the tracks themselves) into a folder of files. One at a time; more wait
//! their turn. The folder is the desk's exports folder's, on this machine only, or, asked
//! (`store: "library"`), the media library's `Exports/`, where its look finds the files
//! as items that stay on this campus: written there once, in a hidden folder the look
//! passes over, given its name when the export is done.
//!
//! While a pass runs it has the desk: the clock thread stands by ([`Renders::parks_clock`])
//! and the pass reads each block from the recording's files itself, so a slow disk or a
//! slow plugin makes the pass slower, never the export wrong (no block is ever silence
//! for want of time, nor without its plugins). A plugin that crashes or hangs, and a mix
//! that can't be read, end the export as failed.
//!
//! An export is made as edited (§M.37): through the edit list open on the recording, or
//! another named, as it was when the export was asked for (a later edit doesn't change
//! it); `from`, `to` and the chapters are then on the list's timeline.
//!
//! While an export runs the desk is not changed ([`BUSY`]), nor the edit lists of the
//! recording exported ([`EDIT_BUSY`]). The desk delays what goes through it (its plugins,
//! the noise suppression's line-up): a pass runs on past the range's end by that much, and
//! each file is placed by its own delay, so every file of an export is the range, to the
//! sample. The exports under way and waiting are kept in a file ([`KEPT`]) while there are
//! any: those a crash cut short are told at the desk's next start ([`tell_left`]).

use super::edit::{EditAsked, Through};
use super::recording::To;
use super::{Console, Shared};
use crate::record::Session;
use crate::record::edit::{Lane as EditLane, Lengths};
use crate::record::markers::{Marker, MarkerList};
use crate::render::finish::{self, Chapter, Plan, RawWriter, Stream, Watch};
use crate::render::{Format, Pos, Spec, Store, What, plain_name, to_plain_name};
use idn_common::ffmpeg::{Program, with_code};
use idn_common::sync::LockOk as _;
use idn_library::index::EXPORTS;
use idn_library::recording::touched_within;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Exports waiting, at most.
const QUEUE_MAX: usize = 32;
/// The longest the plugin host waits for a plugin's block in a pass (the clock waits a
/// fraction of a block): one later than that hangs, and the export fails.
const PLUGIN_WAIT: Duration = Duration::from_secs(30);
/// The longest a pass waits for the host's answer: that, and time for it to come.
const HOST_WAIT: Duration = Duration::from_secs(35);
/// Sound run through the desk before the range, seconds: its dynamics and tails are
/// where they would be had it played up to there.
const PRE_ROLL_S: u64 = 2;
/// How long the desk's stop waits for the export under way to give up: one held by a disk
/// that doesn't answer is left behind.
const STOP_WAIT: Duration = Duration::from_secs(15);
/// What an export's folder says of it, beside its files (`render_done`'s fields).
const ABOUT: &str = "export.json";
/// A hidden folder of an export in the library this long untouched was left by a desk
/// that stopped while it wrote it.
const PART_STALE: Duration = Duration::from_secs(60);
/// The exports under way and waiting, in the desk's state folder while there are any.
const KEPT: &str = "exports-running.json";
/// Why a change of the desk is refused while an export runs.
pub(super) const BUSY: &str = "an export is running: the desk can't be changed until it \
                               ends (render_cancel stops it)";
/// Why a change of an edit list is refused while an export of its recording runs.
pub(super) const EDIT_BUSY: &str = "an export of this recording is running: its edit \
                                    lists can't be changed until it ends (render_cancel \
                                    stops it)";
/// Why an export is refused while the desk records: a pass takes the desk from its clock,
/// and the recording would miss that time.
pub(super) const RECORDING: &str = "this desk is recording: stop the recording before an \
                                    export (an export takes the desk while it runs)";
/// Why a recording is refused while an export runs or waits.
pub(super) const NO_RECORDING: &str = "an export is running or waiting: the desk can't \
                                       record until it ends (render_cancel stops it)";
/// What an export a crash cut short is told to have ended with.
const LEFT: &str = "the desk stopped while the export was made";
/// …and one that was waiting.
const LEFT_WAITING: &str = "the desk stopped before the export was started";

/// An export asked for.
struct Job {
    id: u64,
    recording: String,
    dir: PathBuf,
    /// The folder its own is made in: the exports folder, or the library's `Exports/`.
    root: PathBuf,
    spec: Spec,
    /// The edit list it is made through, as it was when asked for; `None`: as recorded.
    edit: Option<Through>,
}

impl Job {
    /// How it is called in a refusal: its number, and its name when it was given one.
    fn called(&self) -> String {
        match &self.spec.name {
            Some(n) => format!("export {} ({n:?})", self.id),
            None => format!("export {}", self.id),
        }
    }

    fn json(&self) -> Value {
        let mut v = json!({"id": self.id, "recording": self.recording,
            "what": self.spec.what.iter().map(|w| w.json()).collect::<Vec<_>>(),
            "format": self.spec.format.json()});
        edit_fields(&mut v, self.edit.as_ref());
        v
    }
}

/// `edit` (the list's name; null: as recorded) and `edit_rev` (its revision) in `v`.
fn edit_fields(v: &mut Value, edit: Option<&Through>) {
    v["edit"] = json!(edit.map(|t| &t.list.edit));
    v["edit_rev"] = json!(edit.map(|t| t.list.rev));
}

#[derive(Default)]
struct Inner {
    queue: VecDeque<Job>,
    /// The one under way: its recording's folder, and how it is called.
    under_way: Option<(PathBuf, String)>,
    /// The one under way, as its state says it; the folder it writes in, once made.
    running: Option<Value>,
    folder: Option<PathBuf>,
    /// How the last one ended.
    last: Option<Value>,
    next_id: u64,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// A desk's exports: the one under way and those waiting.
#[derive(Default)]
pub(super) struct Renders {
    /// A pass has the desk; and the clock thread has seen so.
    hold: AtomicBool,
    parked: AtomicBool,
    /// The one under way is to stop; the desk is stopping (none starts).
    cancel: AtomicBool,
    stopping: AtomicBool,
    /// The one under way: how far (0 to 1000) and how fast (hundredths of real time).
    done: AtomicU32,
    speed: AtomicU32,
    inner: Mutex<Inner>,
    /// The folder of the recording an export runs of now ([`Running`]).
    of: Mutex<Option<PathBuf>>,
    /// The file [`KEPT`] written by one at a time.
    keeping: Mutex<()>,
}

/// An export running, until dropped (however it ends): the desk refuses changes.
pub(super) struct Running<'a>(&'a Renders);

impl<'a> Running<'a> {
    /// One of the recording in `dir`, begun between two changes of the desk (a change
    /// under way is done first).
    pub(super) fn begin(sh: &'a Shared, dir: &Path) -> Running<'a> {
        let _turn = sh.editing.lock_ok();
        *sh.render.of.lock_ok() = Some(dir.to_owned());
        Running(&sh.render)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        *self.0.of.lock_ok() = None;
    }
}

impl Renders {
    /// For the clock thread, each block: whether a pass has the desk (the clock then runs
    /// no block).
    pub(super) fn parks_clock(&self) -> bool {
        let hold = self.hold.load(Ordering::Acquire);
        self.parked.store(hold, Ordering::Release);
        hold
    }

    /// Whether an export runs now: the desk is not changed ([`BUSY`]).
    pub(super) fn running(&self) -> bool {
        self.of.lock_ok().is_some()
    }

    /// Whether an export runs or waits its turn.
    pub(super) fn pending(&self) -> bool {
        let g = self.inner.lock_ok();
        g.running.is_some() || !g.queue.is_empty()
    }

    /// Refused while an export of the recording in `dir` runs ([`EDIT_BUSY`]).
    pub(super) fn not_exported(&self, dir: &Path) -> Result<(), String> {
        if self.of.lock_ok().as_deref() == Some(dir) {
            return Err(EDIT_BUSY.into());
        }
        Ok(())
    }

    /// Refused while an export of the recording in `dir` runs or waits (it is not to be
    /// moved, renamed or deleted), with which one.
    pub(super) fn not_wanted(&self, dir: &Path) -> Result<(), String> {
        let g = self.inner.lock_ok();
        let running = g.under_way.as_ref().filter(|(d, _)| d == dir);
        let (which, how) = match running {
            Some((_, called)) => (called.clone(), "runs"),
            None => match g.queue.iter().find(|j| j.dir == dir) {
                Some(j) => (j.called(), "waits its turn"),
                None => return Ok(()),
            },
        };
        Err(format!(
            "{which} of this recording {how}: it can't be moved, renamed or deleted until \
             that ends (render_cancel stops it)"
        ))
    }

    /// The desk stops: the export under way given up, its thread ended.
    pub(super) fn stop(&self) {
        let t = {
            let mut g = self.inner.lock_ok();
            // (With the queue held: an export begun at this moment starts with `cancel`
            // let go, and would run to its end.)
            self.stopping.store(true, Ordering::Relaxed);
            self.cancel.store(true, Ordering::Relaxed);
            g.queue.clear();
            g.thread.take()
        };
        if let Some(t) = t
            && !idn_common::worker::join_within(t, STOP_WAIT)
        {
            idn_open_protocol::log::log(
                "mixer: the export under way doesn't end (its disk doesn't answer): left",
            );
        }
    }

    fn state(&self) -> Value {
        let g = self.inner.lock_ok();
        let running = g.running.clone().map(|mut r| {
            r["done"] = json!(f64::from(self.done.load(Ordering::Relaxed)) / 1000.0);
            r["speed"] = json!(f64::from(self.speed.load(Ordering::Relaxed)) / 100.0);
            r["cancelling"] = json!(self.cancel.load(Ordering::Relaxed));
            r
        });
        json!({"running": running,
            "queued": g.queue.iter().map(Job::json).collect::<Vec<_>>(),
            "last": g.last})
    }
}

/// The desk held by a pass until dropped.
struct Hold<'a>(&'a Renders);

impl<'a> Hold<'a> {
    /// Takes the desk from the clock thread: once it has seen so (it looks every block).
    fn take(r: &'a Renders, stop: &AtomicBool) -> Result<Hold<'a>, String> {
        r.hold.store(true, Ordering::Release);
        let h = Hold(r);
        let end = Instant::now() + Duration::from_secs(5);
        while !r.parked.load(Ordering::Acquire) {
            if stop.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            if Instant::now() > end {
                return Err("the desk's clock did not stand by".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(h)
    }
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.0.hold.store(false, Ordering::Release);
    }
}

impl Console {
    /// Where exports go: the configured folder, else `exports` in the desk's state
    /// directory (without one, in the desk program's folder).
    pub fn exports_dir(&self) -> PathBuf {
        let c = &self.shared.cfg;
        c.exports.clone().unwrap_or_else(|| {
            c.state_dir
                .clone()
                .unwrap_or_else(|| idn_common::paths::program_dir("mixer"))
                .join("exports")
        })
    }

    /// Asks for an export (`render`'s fields: [`Spec::from_json`], and `recording`, the
    /// recording's folder name; without it, the one the soundcheck has loaded): `{"id"}`.
    /// It starts when those asked for before it are done; `render_done` or
    /// `render_failed` tells its end. On an offline desk only. `store`: `"local"`, a new
    /// folder of the exports folder (refused when that folder is in the media library);
    /// `"library"`, a new folder of the library's `Exports/` (the end's `library` says
    /// where), refused at once when the desk has no library. `edit` (§M.37): absent, made
    /// through the edit list open on the recording (when one is; else as recorded);
    /// `false`, as recorded; a name, through that list of the recording (refused when it
    /// has none). The list is taken as it is now. While it runs, changes of the desk and
    /// of the recording's edit lists are refused. Refused while this desk records, as a
    /// recording is while an export runs or waits. Answered `{"id", "edit", "edit_rev"}`.
    pub fn render(&self, v: &Value) -> Result<Value, String> {
        let sh = &self.shared;
        if !sh.cfg.offline {
            return Err("exports are an offline desk's (start one on the recording)".into());
        }
        // (Where an export goes is `store`'s to say.)
        if !v["library"].is_null() {
            return Err("library: use store (\"library\" or \"local\")".into());
        }
        let spec = Spec::from_json(v)?;
        let asked = match &v["edit"] {
            Value::Null => EditAsked::Open,
            Value::Bool(false) => EditAsked::Recorded,
            Value::String(n) => EditAsked::Named(n),
            _ => return Err("edit: an edit list's name, or false (as recorded)".into()),
        };
        let recording = match v["recording"].as_str() {
            Some(n) => n.to_owned(),
            None => sh
                .soundcheck
                .lock_ok()
                .as_ref()
                .map(|s| s.name.clone())
                .ok_or("recording: which one (none is loaded)")?,
        };
        if !plain_name(&recording) {
            return Err("recording: a recording's folder name".into());
        }
        // (Wherever it is: the library's recordings, or the desk's folder.)
        let dir = self.recording_dir(&recording)?;
        self.not_in_use(&dir, To::Use)?;
        // Every file there and readable now: an export never renders a missing part as
        // silence. (A track the manifest names whose file isn't there is left out of it,
        // and said: `missing`.)
        let mut s = Session::open_now(&dir).map_err(|e| format!("{recording}: {e}"))?;
        if s.rate != sh.rate {
            return Err(format!(
                "{recording} is at {} Hz and this desk at {} Hz",
                s.rate, sh.rate
            ));
        }
        let edit = self.edit_through(&dir, &recording, asked)?;
        if let Some(t) = &edit {
            s.set_plan(Some(t.plan.clone()));
        }
        // A recording still being made (§M.36): refused at once when nothing of the range
        // is there yet (the pass holds it to what is there as it starts).
        if s.following() {
            let markers = MarkerList::load(&dir, s.rate)
                .map(|l| l.markers)
                .unwrap_or_default();
            let shown = placed(&markers, edit.as_ref(), &s.ground());
            range(&spec, s.frames, s.rate, &markers, &shown, &recording).map_err(|e| {
                format!(
                    "{e}: {recording} is being made, {:.1} s of it there so far",
                    s.frames as f64 / f64::from(s.rate.max(1))
                )
            })?;
        }
        if spec.format.encoded() {
            Program::Ffmpeg.find()?;
        }
        let root = self.export_root(spec.store)?;
        // (Told when asked, for a name given: one made up is checked when it is made.)
        if spec.store == Store::Library
            && let Some(n) = &spec.name
            && let Some(busy) = part_busy(&part_dir(&root, n))
        {
            return Err(busy);
        }
        // (No recording starts between this look and the export's place in the queue.)
        let _no_start = sh.starting.lock_ok();
        if sh.recorder.lock_ok().is_some() {
            return Err(RECORDING.into());
        }
        let mut g = sh.render.inner.lock_ok();
        if g.queue.len() >= QUEUE_MAX {
            return Err(format!("{QUEUE_MAX} exports are waiting already"));
        }
        // (Moved, renamed or deleted since it was looked at above, or being so now.)
        self.not_in_use(&dir, To::Use)?;
        if !dir.is_dir() {
            return Err(format!("no recording {recording:?}"));
        }
        g.next_id += 1;
        let id = g.next_id;
        let mut answer = json!({"id": id});
        edit_fields(&mut answer, edit.as_ref());
        g.queue.push_back(Job {
            id,
            recording,
            dir,
            root,
            spec,
            edit,
        });
        if g.thread.as_ref().is_none_or(|t| t.is_finished()) {
            let sh = sh.clone();
            let t = std::thread::Builder::new()
                .name("idn-mixer-export".into())
                .spawn(move || work(&sh));
            match t {
                Ok(t) => g.thread = Some(t),
                Err(e) => {
                    g.queue.pop_back();
                    return Err(e.to_string());
                }
            }
        }
        drop(g);
        keep(sh);
        self.bump();
        Ok(answer)
    }

    /// Gives up export `id` (waiting or under way); `None`: the one under way.
    pub fn render_cancel(&self, id: Option<u64>) -> Result<(), String> {
        let r = &self.shared.render;
        let mut g = r.inner.lock_ok();
        let running = g.running.as_ref().and_then(|v| v["id"].as_u64());
        if id.is_none_or(|i| Some(i) == running) {
            if running.is_none() {
                return Err("no export is under way".into());
            }
            r.cancel.store(true, Ordering::Relaxed);
            drop(g);
            self.bump();
            return Ok(());
        }
        let n = g.queue.len();
        g.queue.retain(|j| Some(j.id) != id);
        if g.queue.len() == n {
            return Err("no such export".into());
        }
        drop(g);
        keep(&self.shared);
        self.bump();
        Ok(())
    }

    /// The exports: `{"running": {id, recording, what, format, done, speed, cancelling} |
    /// null, "queued": [...], "last": {id, ok, …} | null}`; `done` 0 to 1, `speed` in times
    /// real time, `cancelling` true once it is given up, until it has ended (a disk that
    /// doesn't answer can hold that up). One that failed has its `error`, and a `code` when FFmpeg's program was
    /// missing ([`idn_common::ffmpeg::NOT_FOUND`]). Done, `store` says where it went; one stored in the library has
    /// `library`: `{"folder", "items": [{"what", "file", "path"}]}` (library paths). One
    /// the desk stopped in the middle of (a crash) is the next start's `last`, with
    /// `interrupted: true` and the `folder` of what it had written.
    pub fn render_state(&self) -> Value {
        self.shared.render.state()
    }

    /// The folder an export stored at `store` is made in: the exports folder, refused
    /// when it is in the media library (its files would be items there, made as they
    /// are written); the library's `Exports/`, refused when the desk has no library.
    /// Nothing is made here: a folder not there yet is compared as it will be
    /// ([`real_path`]). Refused while its disk isn't there.
    fn export_root(&self, store: Store) -> Result<PathBuf, String> {
        let library = self.library_root();
        let root = match store {
            Store::Local => {
                let root = self.exports_dir();
                if let Some(lib) = &library
                    && library_path(lib, &root).is_some()
                {
                    return Err(format!(
                        "store: the exports folder {} is in the media library: give the desk \
                         an exports folder outside the library",
                        root.display()
                    ));
                }
                root
            }
            Store::Library => library.map(|l| l.join(EXPORTS)).ok_or_else(|| {
                "store: this desk has no media library to publish in (an offline desk is \
                 started with one: --library)"
                    .to_owned()
            })?,
        };
        self.shared.places.disks().there(&root)?;
        Ok(root)
    }
}

/// `p` as the file system names it (links followed): its nearest folder that is there
/// canonicalised, the rest of it (not there yet) after that as given.
fn real_path(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = p;
    loop {
        if let Ok(mut real) = at.canonicalize() {
            real.extend(rest.iter().rev());
            return real;
        }
        match (at.parent(), at.file_name()) {
            (Some(up), Some(name)) => {
                rest.push(name.to_owned());
                at = if up.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    up
                };
            }
            _ => return p.to_owned(),
        }
    }
}

/// `p` as a path in the library at `lib` (`/` between folders; "" the library itself),
/// when it is in it.
fn library_path(lib: &Path, p: &Path) -> Option<String> {
    let rel = real_path(p).strip_prefix(real_path(lib)).ok()?.to_owned();
    let parts: Vec<String> = rel
        .iter()
        .map(|c| c.to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

/// The exports' thread: each waiting one in turn, until none waits.
fn work(sh: &Arc<Shared>) {
    let r = &sh.render;
    loop {
        let job = {
            let mut g = r.inner.lock_ok();
            if r.stopping.load(Ordering::Relaxed) {
                return;
            }
            let Some(job) = g.queue.pop_front() else {
                // (With the queue held: an export asked for from here on starts a thread. It
                // saw this one not quite ended, and stayed in the queue.)
                g.thread = None;
                return;
            };
            g.running = Some(job.json());
            g.under_way = Some((job.dir.clone(), job.called()));
            // (With the queue held, as a cancel and the desk's stop are given: one that
            // comes from here on is this export's, and is never wiped.)
            r.cancel.store(false, Ordering::Relaxed);
            job
        };
        keep(sh);
        let running = Running::begin(sh, &job.dir);
        r.done.store(0, Ordering::Relaxed);
        r.speed.store(0, Ordering::Relaxed);
        sh.version.bump();
        // (A panic in it ends this export only: "an export is running" stayed for good.)
        let run = std::panic::AssertUnwindSafe(|| pass(sh, &job));
        let result = std::panic::catch_unwind(run)
            .unwrap_or_else(|_| Err("a fault in the program ended it (the log says where)".into()));
        // (Before its end is told: who waited for it may change the desk at once.)
        drop(running);
        let last = match result {
            Ok(mut v) => {
                v["ok"] = json!(true);
                let said = match job.spec.store {
                    Store::Local => format!("Export of {:?} done", job.recording),
                    Store::Library => format!(
                        "Export of {:?} done, in the library's {}",
                        job.recording,
                        v["library"]["folder"].as_str().unwrap_or("")
                    ),
                };
                sh.events.emit("render_done", "info", &said, v.clone());
                v
            }
            Err(e) => {
                let mut v = job.json();
                v["ok"] = json!(false);
                v["error"] = json!(e);
                v["cancelled"] = json!(e == "cancelled");
                let v = with_code(v);
                sh.events.emit(
                    "render_failed",
                    if e == "cancelled" { "info" } else { "error" },
                    &format!("Export of {:?}: {e}", job.recording),
                    v.clone(),
                );
                v
            }
        };
        let mut g = r.inner.lock_ok();
        g.running = None;
        g.under_way = None;
        g.folder = None;
        g.last = Some(last);
        drop(g);
        keep(sh);
        sh.version.bump();
    }
}

/// The exports under way and waiting written to [`KEPT`] in the desk's state folder (none:
/// the file removed), for the next start to tell those a crash cut short.
pub(super) fn keep(sh: &Shared) {
    let Some(dir) = &sh.cfg.state_dir else {
        return;
    };
    let r = &sh.render;
    let _one = r.keeping.lock_ok();
    let kept = {
        let g = r.inner.lock_ok();
        let running = g.running.clone().map(|mut v| {
            if let Some(f) = &g.folder {
                v["folder"] = json!(f.to_string_lossy());
            }
            v
        });
        let queued: Vec<Value> = g.queue.iter().map(Job::json).collect();
        (running.is_some() || !queued.is_empty())
            .then(|| json!({"running": running, "queued": queued}))
    };
    let path = dir.join(KEPT);
    let done = match kept {
        Some(v) => std::fs::create_dir_all(dir).and_then(|()| {
            idn_common::fsutil::write_atomic(&path, &serde_json::to_vec(&v).unwrap_or_default())
        }),
        None => match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    };
    if let Err(e) = done {
        idn_open_protocol::log::log(&format!("mixer: {}: {e}", path.display()));
    }
}

/// As a desk starts: the exports the one before had under way and waiting when it
/// stopped without ending them (a crash, a power cut) told: `render_failed` for each, with
/// `interrupted: true` and, when some of it was written, its `folder` (left as it is); the
/// one that was under way is the state's `last`. Their ids are not given again.
pub(super) fn tell_left(sh: &Shared) {
    let dir = sh.cfg.state_dir.as_deref();
    let kept = super::load_state(dir, KEPT, |b| serde_json::from_slice::<Value>(b).ok());
    // (One that can't be read now is left as it is, to be told at a next start.)
    let Ok(kept) = kept else { return };
    let waiting = kept["queued"].as_array().into_iter().flatten();
    let running = Some(&kept["running"]).filter(|v| v.is_object());
    let mut last = None;
    let mut next = 0;
    for (v, why) in running
        .map(|v| (v, LEFT))
        .into_iter()
        .chain(waiting.map(|v| (v, LEFT_WAITING)))
    {
        next = next.max(v["id"].as_u64().unwrap_or(0));
        let mut v = v.clone();
        let folder = v["folder"].as_str().map(PathBuf::from);
        // (Made whole, the desk stopped before it noted so.)
        if folder.as_ref().is_some_and(|f| f.join(ABOUT).is_file()) {
            continue;
        }
        let mut said = format!("Export of {}: {why}", v["recording"]);
        match folder.filter(|f| f.is_dir()) {
            Some(f) => said += &format!(" (what it had written is in {})", f.display()),
            None => {
                v.as_object_mut().map(|o| o.remove("folder"));
            }
        }
        v["ok"] = json!(false);
        v["error"] = json!(why);
        v["cancelled"] = json!(false);
        v["interrupted"] = json!(true);
        idn_open_protocol::log::log(&format!("mixer: {said}"));
        sh.events.emit("render_failed", "error", &said, v.clone());
        last.get_or_insert(v);
    }
    {
        let mut g = sh.render.inner.lock_ok();
        g.next_id = g.next_id.max(next);
        g.last = last;
    }
    keep(sh);
}

/// Where a lane's sound comes from, each block.
#[derive(Clone, Copy)]
enum Src {
    /// Bus channels `j` and `j + 1`.
    Buses(usize),
    /// Channel `i` after its processing and fader.
    Stem(usize),
    /// Desk input `i` as the recording has it.
    Track(usize),
}

impl Src {
    /// Its file's channels.
    fn channels(self) -> usize {
        match self {
            Src::Buses(_) => 2,
            Src::Stem(_) | Src::Track(_) => 1,
        }
    }
}

/// Where a lane's sound goes: straight into its file, or (a mix with a loudness target)
/// raw, to be measured first.
enum Out {
    Stream(Stream),
    Raw(RawWriter),
}

/// One file being made.
struct Lane {
    what: What,
    /// Its path in the export's folder.
    file: String,
    src: Src,
    out: Out,
    /// The next frame of the recording (or the timeline) it writes.
    next: u64,
    /// Its part of the block, copied from the desk: the frames of silence before it, its
    /// frames, and its sound (a mono one's in the first).
    part: (u64, usize),
    sound: [Vec<f32>; 2],
}

impl Lane {
    /// Its part of the block written.
    fn write(&mut self, silent: &[f32]) -> Result<(), String> {
        let sides = self.src.channels();
        let (mut gap, n) = self.part;
        while gap > 0 {
            let n = gap.min(silent.len() as u64) as usize;
            put(&mut self.out, &[&silent[..n]; 2][..sides], n)?;
            gap -= n as u64;
        }
        if n > 0 {
            let [a, b] = &self.sound;
            put(&mut self.out, &[&a[..], &b[..]][..sides], n)?;
        }
        self.next += self.part.0 + n as u64;
        self.part = (0, 0);
        Ok(())
    }
}

/// `n` frames of `ch` written to `out`.
fn put(out: &mut Out, ch: &[&[f32]], n: usize) -> Result<(), String> {
    match out {
        Out::Stream(s) => s.write(ch, n),
        Out::Raw(w) => w.write(ch, n).map_err(|e| e.to_string()),
    }
}

/// What of a block a lane writes that has come to frame `next` of a range ending at `b`:
/// the block's first frame is the recording's frame `at` (before its start: below 0),
/// `bs` frames long. First the frames of silence for those the desk passed over (its
/// delay got shorter in the pass), then the block's own from `skip` to `end`.
fn due(next: u64, b: u64, at: i64, bs: usize) -> (u64, usize, usize) {
    let (next, b) = (next as i64, b as i64);
    let from = next.max(at).min(b);
    let to = (at + bs as i64).min(b).max(from);
    let end = (to - at).max(0) as usize;
    ((from - next) as u64, end - (to - from) as usize, end)
}

/// Frames `skip..end` of a block's channel; of silence when the channel has none (a
/// channel at rest, a bus the desk doesn't have).
fn cut<'a>(s: Option<&'a [f32]>, silent: &'a [f32], skip: usize, end: usize) -> &'a [f32] {
    match s {
        Some(s) if s.len() >= end => &s[skip..end],
        _ => &silent[..end - skip],
    }
}

/// `HhMMmSSs` of `frames` at `rate`, for a folder's name.
fn name_time(frames: u64, rate: u32) -> String {
    let s = frames / u64::from(rate.max(1));
    format!("{}h{:02}m{:02}s", s / 3600, s / 60 % 60, s % 60)
}

/// The hidden folder an export to the library is written in, beside the one it becomes
/// (the library's look passes over a name with a leading dot).
fn part_dir(root: &Path, name: &str) -> PathBuf {
    root.join(format!(".{name}.part"))
}

/// The hidden folder `part` made, empty: one there already left by a desk that stopped
/// while it wrote it (nothing in it changed for [`PART_STALE`]) taken away first; one
/// still being written refused.
fn make_part(part: &Path) -> Result<(), String> {
    let said = |e: std::io::Error| format!("{}: {e}", part.display());
    if let Some(root) = part.parent() {
        std::fs::create_dir_all(root).map_err(said)?;
    }
    if part.is_dir() {
        if let Some(busy) = part_busy(part) {
            return Err(busy);
        }
        std::fs::remove_dir_all(part).map_err(said)?;
    }
    std::fs::create_dir(part).map_err(said)
}

/// Why the hidden folder `part` can't be taken now: it is there and something in it
/// changed within [`PART_STALE`] (an export of that name being written).
fn part_busy(part: &Path) -> Option<String> {
    (part.is_dir() && touched_within(part, PART_STALE, 2)).then(|| {
        format!(
            "an export of that name is being made in the library ({}): another name, or a \
             moment later",
            part.display()
        )
    })
}

/// The hidden folder `part`, its export done, given the name of the empty folder `to`
/// kept for it.
fn put_in_place(part: &Path, to: &Path) -> Result<(), String> {
    if std::fs::rename(part, to).is_ok() {
        return Ok(());
    }
    // (Where a folder isn't renamed over an empty one: that one taken away first.)
    let _ = std::fs::remove_dir(to);
    std::fs::rename(part, to).map_err(|e| format!("{}: {e}", to.display()))
}

/// A new folder `name` in `root` (` (2)`, ` (3)`… when taken).
fn fresh_dir(root: &Path, name: &str) -> Result<PathBuf, String> {
    idn_common::fsutil::new_folder(root, name, |_| false)
        .map_err(|e| format!("{}: {e}", root.join(name).display()))
}

/// A marker as an export goes by it: what `from` and `to` name it by (`None`: nothing),
/// its place in what is exported (frames from its start), its name.
struct Placed {
    pos: Option<Pos>,
    at: u64,
    name: String,
}

/// A recording's `markers` as an export's range and chapters go by them, in the order of
/// their places: as recorded; through an edit list (on what is recorded, `g`), the
/// list's timeline markers and the recorded ones where they show on its timeline (one in
/// a part cut away not at all; one in a part used twice twice).
fn placed(markers: &[Marker], edit: Option<&Through>, g: &Lengths) -> Vec<Placed> {
    let recorded = |m: &Marker, at: u64| Placed {
        pos: Some(Pos::Marker(u64::from(m.id))),
        at,
        name: m.name.clone(),
    };
    let mut v: Vec<Placed> = match edit {
        None => markers.iter().map(|m| recorded(m, m.at_samples)).collect(),
        Some(t) => {
            let mut v: Vec<Placed> = markers
                .iter()
                .flat_map(|m| {
                    t.list
                        .places_of(EditLane::All, m.at_samples, g)
                        .into_iter()
                        .map(move |(_, at)| recorded(m, at))
                })
                .collect();
            v.extend(t.list.markers.iter().map(|m| {
                Placed {
                    pos: m
                        .id
                        .strip_prefix('m')
                        .and_then(|n| n.parse().ok())
                        .map(Pos::Timeline),
                    at: m.at,
                    name: m.name.clone(),
                }
            }));
            v
        }
    };
    v.sort_by_key(|p| p.at);
    v
}

/// The range `spec` asks for, frames, in a recording (or an edit list's timeline) `len`
/// frames long at `rate`, its markers where they are (`shown`, of the recording's
/// `markers`): `from` and `to` held to its length; refused when nothing is in it.
fn range(
    spec: &Spec,
    len: u64,
    rate: u32,
    markers: &[Marker],
    shown: &[Placed],
    recording: &str,
) -> Result<(u64, u64), String> {
    let find = |p: Pos| shown.iter().find(|m| m.pos == Some(p)).map(|m| m.at);
    let at = |p: Option<Pos>, or: u64| -> Result<u64, String> {
        Ok(match p {
            None => or,
            Some(Pos::Seconds(s)) => (s * f64::from(rate)).round() as u64,
            Some(p @ Pos::Marker(id)) => find(p).ok_or_else(|| {
                if markers.iter().any(|m| u64::from(m.id) == id) {
                    format!("marker {id} of {recording} is cut away by the edit list")
                } else {
                    format!("no marker {id} in {recording}")
                }
            })?,
            Some(p @ Pos::Timeline(n)) => {
                find(p).ok_or_else(|| format!("no marker m{n} on the edit list's timeline"))?
            }
        }
        .min(len))
    };
    let (a, b) = (at(spec.from, 0)?, at(spec.to, len)?);
    if a >= b {
        return Err("nothing in that range".into());
    }
    Ok((a, b))
}

/// One export: the folder made and filled; what it holds. On an error the folder is
/// taken away again. Of a recording still being made, what is there as it starts. In the
/// library, written in a hidden folder that is given the export's name once it is done
/// (its look never takes in half of one).
fn pass(sh: &Shared, job: &Job) -> Result<Value, String> {
    let spec = &job.spec;
    let mut session = Session::open_now(&job.dir).map_err(|e| format!("{}: {e}", job.recording))?;
    // (Through the list, its places and its length are the timeline's.)
    if let Some(t) = &job.edit {
        session.set_plan(Some(t.plan.clone()));
    }
    let rate = session.rate;
    // (None saved is none; some that can't be read would be missing from it unsaid.)
    let markers = MarkerList::load(&job.dir, rate)
        .map_err(|e| format!("the markers of {}: {e}", job.recording))?
        .markers;
    let shown = placed(&markers, job.edit.as_ref(), &session.ground());
    let (a, b) = range(spec, session.frames, rate, &markers, &shown, &job.recording)?;
    let frames = b - a;
    let chapters: Vec<Chapter> = if spec.chapters {
        shown
            .iter()
            .filter(|m| (a..b).contains(&m.at))
            .map(|m| Chapter {
                at_s: (m.at - a) as f64 / f64::from(rate),
                name: m.name.clone(),
            })
            .collect()
    } else {
        Vec::new()
    };
    let name = spec.name.clone().unwrap_or_else(|| {
        // (Through a list: its name too.)
        let of = match &job.edit {
            Some(t) => format!("{} {}", job.recording, t.list.edit),
            None => job.recording.clone(),
        };
        // (A recording being made: never named as if whole.)
        if (a, b) == (0, session.frames) && !session.following() {
            to_plain_name(&of)
        } else {
            to_plain_name(&format!(
                "{of} {}-{}",
                name_time(a, rate),
                name_time(b, rate)
            ))
        }
    });
    let library = spec.store == Store::Library;
    // (Looked at again: it may have waited long, and its disk gone since.)
    let disks = sh.places.disks();
    disks.there(&job.root)?;
    let dir = if library {
        let part = part_dir(&job.root, &name);
        make_part(&part)?;
        part
    } else {
        fresh_dir(&job.root, &name)?
    };
    sh.render.inner.lock_ok().folder = Some(dir.clone());
    keep(sh);
    let missing = session.missing();
    let r = fill(sh, job, &mut session, (a, b), &chapters, &dir).and_then(|files| {
        // The folder it ends in (in the library, kept for it now: its name is known).
        let at = if library {
            disks.there(&job.root)?;
            fresh_dir(&job.root, &name)?
        } else {
            dir.clone()
        };
        let made = at
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // In the library: its sound files by their paths there, as its look lists them.
        let folder = format!("{EXPORTS}/{made}");
        let items: Vec<Value> = files
            .iter()
            .map(|f| {
                let file = f["file"].as_str().unwrap_or("");
                json!({"what": f["what"], "file": file, "path": format!("{folder}/{file}")})
            })
            .collect();
        let mut v = json!({
            "id": job.id, "recording": job.recording, "folder": at.to_string_lossy(),
            "name": made, "store": spec.store.name(),
            "rate": rate,
            "from_s": a as f64 / f64::from(rate), "to_s": b as f64 / f64::from(rate),
            "seconds": frames as f64 / f64::from(rate),
            "format": spec.format.json(), "files": files,
            "chapters": chapters.iter().map(|c| json!({"at_s": c.at_s, "name": c.name}))
                .collect::<Vec<_>>(),
        });
        edit_fields(&mut v, job.edit.as_ref());
        if !missing.is_empty() {
            v["missing"] = json!(missing);
        }
        if library {
            v["library"] = json!({"folder": folder, "items": items});
        }
        let about = dir.join(ABOUT);
        let placed = std::fs::write(&about, serde_json::to_vec_pretty(&v).unwrap_or_default())
            .map_err(|e| format!("{}: {e}", about.display()))
            .and_then(|()| {
                if library {
                    put_in_place(&dir, &at)
                } else {
                    Ok(())
                }
            });
        if placed.is_err() && library {
            // (Kept for it a moment ago, still empty.)
            let _ = std::fs::remove_dir(&at);
        }
        placed.map(|()| v)
    });
    if r.is_ok() {
        // (The exports folder looked at with one in it: told by when its disk goes.)
        let _ = disks.there(&job.root);
    } else {
        // (Made by this pass a moment ago: nothing of anyone else's is in it.)
        let _ = std::fs::remove_dir_all(&dir);
    }
    r
}

/// What a file of `frames` frames takes at the least while it is made, bytes: a mix
/// `measured` first as raw 32-bit samples, a WAV as its samples; a coded one nothing (how
/// far its sound codes down isn't known before).
fn least_bytes(format: Format, measured: bool, frames: u64, channels: usize) -> u64 {
    let sample = match format {
        _ if measured => 4,
        Format::Wav { float: true } => 4,
        Format::Wav { float: false } => 3,
        Format::Mp3 { .. } | Format::Opus { .. } | Format::Flac => 0,
    };
    frames * channels as u64 * sample
}

/// Refused when a chain has no result in `f`, what the plugin host answered the block
/// before with: its strip would be without its plugins there. The `first` block's are the
/// live desk's last, where one may have been too late or, with a host that has just
/// started, never asked for: it is not judged.
fn answered(d: &crate::desk::Desk, f: &crate::desk::Fetched, first: bool) -> Result<(), String> {
    let secs = PLUGIN_WAIT.as_secs();
    if first {
        return Ok(());
    }
    match d.unanswered(f) {
        Some(chain) => Err(format!(
            "{}: a plugin didn't answer within {secs} s: the export would be without it",
            crate::plugins::strip_name(chain)
        )),
        _ if !f.came() => Err(format!("the plugin host didn't answer within {secs} s")),
        _ => Ok(()),
    }
}

/// The files of one export made in `dir`: each as `{"what", "file", …}`. Its encoders are
/// watched meanwhile: a cancel or the desk's stop ends one that hangs.
fn fill(
    sh: &Shared,
    job: &Job,
    session: &mut Session,
    range: (u64, u64),
    chapters: &[Chapter],
    dir: &Path,
) -> Result<Vec<Value>, String> {
    let watch = Watch::default();
    let cancel = &sh.render.cancel;
    let made = std::thread::scope(|s| {
        // (Dropped however this ends: the scope waits for the watch's thread.)
        let _end = watch.ending();
        std::thread::Builder::new()
            .name("idn-mixer-export-watch".into())
            .spawn_scoped(s, || watch.run(cancel))
            .map_err(|e| e.to_string())?;
        fill_watched(sh, job, session, range, chapters, dir, &watch)
    });
    // (An encoder stopped by the cancel fails with an error of its own.)
    made.map_err(|e| {
        if cancel.load(Ordering::Relaxed) {
            "cancelled".to_owned()
        } else {
            e
        }
    })
}

fn fill_watched(
    sh: &Shared,
    job: &Job,
    session: &mut Session,
    (a, b): (u64, u64),
    chapters: &[Chapter],
    dir: &Path,
    watch: &Watch,
) -> Result<Vec<Value>, String> {
    let spec = &job.spec;
    let r = &sh.render;
    let rate = session.rate;
    let frames = b - a;
    let ffmpeg = if spec.format.encoded() {
        // (Looked for again: it was there when the export was asked for.)
        Some(Program::Ffmpeg.find()?)
    } else {
        None
    };
    let ext = spec.format.ext();
    let (bs, inputs, outputs, settings) = {
        let d = sh.desk.lock_ok();
        (d.block(), d.io().0, d.io().1, d.settings_arc())
    };
    // (A track whose file isn't there feeds nothing: no stem or track of silence is made
    // for it; the end says it, `missing`.)
    let gone = session.missing_inputs();
    let fed: Vec<usize> = session
        .inputs()
        .into_iter()
        .filter(|i| !gone.contains(i))
        .collect();
    // What each lane is: its file and where its sound comes from.
    let mut plan: Vec<(What, String, Src)> = Vec::new();
    for &w in &spec.what {
        match w {
            What::Main => plan.push((w, format!("main.{ext}"), Src::Buses(0))),
            What::Bus(n) => {
                if n > crate::desk::AUX {
                    return Err(format!("bus {n}: the desk has {}", crate::desk::AUX));
                }
                plan.push((w, format!("bus {n}.{ext}"), Src::Buses(2 * n)));
            }
            What::Stems => {
                for (i, c) in settings.channels.iter().enumerate() {
                    // The channels the recording feeds.
                    let input = c.source.unwrap_or(i + 1).wrapping_sub(1);
                    if !fed.contains(&input) {
                        continue;
                    }
                    let label = to_plain_name(&format!("{:02} {}", i + 1, c.name));
                    plan.push((w, format!("stems/{}.{ext}", label.trim()), Src::Stem(i)));
                }
            }
            What::Tracks => {
                for (&input, label) in fed.iter().zip(session.labels_there()) {
                    let label = label.split(" → ").next().unwrap_or("").to_owned();
                    let label = to_plain_name(&format!("{:02} {label}", input + 1));
                    plan.push((
                        w,
                        format!("tracks/{}.{ext}", label.trim()),
                        Src::Track(input),
                    ));
                }
            }
        }
    }
    if plan.is_empty() {
        return Err("nothing to make: the recording feeds no channel of this desk".into());
    }
    for sub in ["stems", "tracks"] {
        if plan
            .iter()
            .any(|(_, f, ..)| f.starts_with(&format!("{sub}/")))
        {
            std::fs::create_dir_all(dir.join(sub)).map_err(|e| e.to_string())?;
        }
    }
    // (Refused before the pass, not after hours of it.)
    let needed = plan
        .iter()
        .map(|(w, _, src)| {
            let measured = w.is_mix() && spec.loudness.is_some();
            least_bytes(spec.format, measured, frames, src.channels())
        })
        .sum();
    crate::record::moving::room(dir, needed).map_err(|e| e.to_string())?;
    let mut lanes = Vec::with_capacity(plan.len());
    for (what, file, src) in plan {
        let channels = src.channels();
        let dst = dir.join(&file);
        // A mix to a loudness target is measured whole before it is written.
        let out = if what.is_mix() && spec.loudness.is_some() {
            let raw = dst.with_extension("raw.f32");
            Out::Raw(RawWriter::create(&raw, rate, channels).map_err(|e| e.to_string())?)
        } else {
            let j = finish::Job {
                plan: Plan::AS_IT_IS,
                // (The tracks are the recording as it is, cut.)
                fades: if what == What::Tracks {
                    Default::default()
                } else {
                    spec.fades
                },
                format: spec.format,
                tags: &spec.tags,
                chapters: if what.is_mix() { chapters } else { &[] },
                ffmpeg: ffmpeg.as_deref(),
            };
            Out::Stream(Stream::open(&dst, rate, channels, frames, &j, watch)?)
        };
        lanes.push(Lane {
            what,
            file,
            src,
            out,
            next: a,
            part: (0, 0),
            sound: [Vec::new(), Vec::new()],
        });
    }
    // The desk's pass, the clock standing by.
    {
        let _hold = Hold::take(r, &r.cancel)?;
        // (Let go of before the desk is: the live desk's plugins answer in time again.)
        let plugins = sh.plugins.patient(PLUGIN_WAIT);
        let pre = a.min(PRE_ROLL_S * u64::from(rate));
        let mut pos = a - pre;
        session.seek(pos).map_err(|e| e.to_string())?;
        let mut planar = vec![vec![0f32; bs]; inputs];
        let mut out = vec![vec![0f32; bs]; outputs];
        let started = Instant::now();
        let silent = vec![0f32; bs];
        // Mix moves (§M.35): the desk set as they have it, block by block, through the
        // list the export is made through (§M.37); its settings given back when the pass
        // ends.
        let list = job.edit.as_ref().map(|t| (&t.list, &t.lengths));
        let mut moves = super::moves::ExportMoves::start(sh, &job.dir, pos, list)?;
        let mut first = true;
        // (Past the range's end by the desk's delay: until every file has all of it.)
        while lanes.iter().any(|l| l.next < b) {
            if r.cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            if let Some(m) = &mut moves {
                m.before_block(pos)?;
            }
            for p in &mut planar {
                p.fill(0.0);
            }
            let block = session.read(bs, inputs).map_err(|e| e.to_string())?;
            for (i, v) in block.into_iter().flatten() {
                if let Some(p) = planar.get_mut(i) {
                    let k = p.len().min(v.len());
                    p[..k].copy_from_slice(&v[..k]);
                }
            }
            // The plugins' block waited for as long as it takes, the desk let go.
            let ask = sh.desk.lock_ok().plugin_ask();
            let stop = || r.cancel.load(Ordering::Relaxed) || plugins.check().is_err();
            let fetched = ask.map(|a| a.patient(HOST_WAIT).wait_unless(stop));
            if r.cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            plugins.check()?;
            let mut d = sh.desk.lock_ok();
            let fetched = fetched.map(|(f, host)| {
                d.give_back(host);
                f
            });
            if let Some(f) = &fetched {
                answered(&d, f, first)?;
            }
            first = false;
            // (No clock runs it: its plugins are waited for.)
            d.next_due(None);
            d.process_fetched(&planar, &mut out, fetched);
            // Each lane's part of this block in the range: what comes out now went in as
            // much before as the desk delays it there. (Copied, and written with the desk
            // let go: a disk that hangs held every thread that wanted the desk.)
            let (stems_late, buses_late) = d.export_latency();
            for l in lanes.iter_mut().filter(|l| l.next < b) {
                let late = match l.src {
                    Src::Buses(_) => buses_late,
                    Src::Stem(_) => stems_late,
                    Src::Track(_) => 0,
                };
                let (gap, skip, end) = due(l.next, b, pos as i64 - late as i64, bs);
                l.part = (gap, end - skip);
                let (one, two) = match l.src {
                    Src::Buses(j) => (d.export_bus(j), d.export_bus(j + 1)),
                    Src::Stem(i) => (d.export_stem(i), None),
                    Src::Track(i) => (planar.get(i).map(Vec::as_slice), None),
                };
                for (to, from) in l.sound.iter_mut().zip([one, two]) {
                    to.clear();
                    to.extend_from_slice(cut(from, &silent, skip, end));
                }
            }
            drop(d);
            for l in &mut lanes {
                l.write(&silent)?;
            }
            pos += bs as u64;
            // The pass is the first nine tenths; the finishing the rest.
            let part = (pos.saturating_sub(a)) as f64 / frames as f64;
            r.done
                .store((part.min(1.0) * 900.0) as u32, Ordering::Relaxed);
            let took = started.elapsed().as_secs_f64().max(1e-3);
            let played = (pos - (a - pre)) as f64 / f64::from(rate);
            r.speed
                .store((played / took * 100.0) as u32, Ordering::Relaxed);
        }
        plugins.check()?;
    }
    // The files finished: those written as they came closed, the measured mixes made.
    let count = lanes.len().max(1) as f32;
    let mut files = Vec::with_capacity(lanes.len());
    for (k, l) in lanes.into_iter().enumerate() {
        let mut about = json!({"what": l.what.json(), "file": l.file});
        match l.out {
            Out::Stream(s) => s.close()?,
            Out::Raw(w) => {
                let raw = w.done().map_err(|e| e.to_string())?;
                let made = (|| {
                    let m = finish::measure(&raw, &r.cancel).map_err(|e| match e.kind() {
                        std::io::ErrorKind::Interrupted => "cancelled".to_owned(),
                        _ => e.to_string(),
                    })?;
                    let plan = match spec.loudness {
                        Some(t) => {
                            // (The loudness as asked; the peak with the coder's room.)
                            let t = crate::render::Target {
                                true_peak: t.true_peak - spec.format.coder_room_db(),
                                ..t
                            };
                            finish::fit(&raw, Plan::of(m, t), t, spec.fades, &r.cancel)?
                        }
                        None => Plan::AS_IT_IS,
                    };
                    let j = finish::Job {
                        plan,
                        fades: spec.fades,
                        format: spec.format,
                        tags: &spec.tags,
                        chapters,
                        ffmpeg: ffmpeg.as_deref(),
                    };
                    finish::finish(&raw, &dir.join(&l.file), &j, &r.cancel, &|p| {
                        let done = 900.0 + 100.0 * (k as f32 + p) / count;
                        r.done.store(done as u32, Ordering::Relaxed);
                    })?;
                    Ok::<_, String>((m, plan))
                })();
                let _ = std::fs::remove_file(&raw.path);
                let (m, plan) = made?;
                about["measured_lufs"] = json!(m.lufs);
                about["measured_true_peak"] = json!(m.true_peak);
                about["gain_db"] = json!(plan.gain_db);
                about["limited"] = json!(plan.ceiling_db.is_some());
            }
        }
        files.push(about);
    }
    r.done.store(1000, Ordering::Relaxed);
    Ok(files)
}

#[cfg(test)]
mod tests;
