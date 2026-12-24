//! The offline desk this machine's Node starts on a recording (idn-mixer.md §M.33,
//! idn-node.md §N.49): an `idn mixer --offline` process with its own state folder and
//! its own API ports, asked for by a program here (`<offline_desk>`) or by a machine of
//! the site over the file channel ([`KIND`]). One per machine. A recording this machine
//! doesn't hold is mirrored from the site's library into the Node's state folder
//! ([`mirror`]): the desk starts once every track has its first seconds here (one the
//! library doesn't have is waited for a short while only, then said missing), and follows
//! the mirror as it grows (a recording still being made too). A recording being made on
//! this machine is followed in place.

mod kept;
mod mirror;

use super::NodeCore;
use super::requests::Req;
use crate::refused::{Code, Refusal};
use idn_common::sync::{LockOk as _, RwLockOk as _};
use idn_library::{self as lib, recording};
use idn_open_protocol::channel::Reply;
use idn_open_protocol::xml::Element;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// The request's type on the site's file channel: its payload the JSON
/// [`NodeCore::offline_desk`] takes, its answer the JSON it gives.
pub const KIND: &str = "idn.desk.offline";

/// The variable the desk's key of this run is handed over in (never on its command
/// line).
const KEY_VAR: &str = "IDN_OFFLINE_DESK_KEY";
/// How long a machine asked over the site may take to answer.
const ASK: Duration = Duration::from_secs(15);
/// How long the desk gets to open its API after it starts.
const UP_WITHIN: Duration = Duration::from_secs(20);
/// How long it gets to end by itself when asked to stop.
const END_WITHIN: Duration = Duration::from_secs(3);
/// How long a discard waits for a send, or a desk's start or end, in the folders it is to
/// remove before it is refused.
const DISCARD_WAIT: Duration = Duration::from_secs(5);

/// This machine's offline desk: none, the recording on its way here, the desk starting or
/// running, or why the last one asked for didn't start.
#[derive(Default)]
pub(crate) struct OfflineDesk {
    now: std::sync::Mutex<State>,
    /// Held while a desk's process starts, and while a stopped one ends: one at a time.
    /// Taken before `now`; with `now` held it is only tried.
    turning: std::sync::Mutex<()>,
    /// Held by the one fetch or mirror that works in the fetched recordings' folder: one
    /// asked for as the last ends waits for that one's last send.
    folders: Arc<std::sync::Mutex<()>>,
    /// Held while room is made among the fetched recordings (their unsent work sent,
    /// folders removed or renamed) and while unsent work is discarded.
    moving: Arc<std::sync::Mutex<()>>,
    /// The folders a desk or its mirror works in: none of them is discarded.
    in_use: kept::InUse,
}

#[derive(Default)]
enum State {
    #[default]
    None,
    Fetching(Fetch),
    Starting(Start),
    Running(Box<Run>),
    Failed {
        recording: String,
        error: String,
    },
}

impl State {
    /// A desk that ended by itself: failed, with its status.
    fn settle(&mut self) {
        if let State::Running(r) = self
            && let Ok(Some(status)) = r.child.try_wait()
        {
            *self = State::Failed {
                recording: r.recording.clone(),
                error: format!("the offline desk ended ({status}); its log (idn-mixer) says why"),
            };
        }
    }

    /// What it is doing, and the recording as it is named and as it was asked for; `None`
    /// when a start may take it.
    fn busy(&self) -> Option<(&'static str, &str, &str)> {
        match self {
            State::None | State::Failed { .. } => None,
            State::Fetching(f) => Some(("fetching", &f.recording, &f.recording)),
            State::Starting(s) => Some(("starting", &s.recording, &s.asked)),
            State::Running(r) => Some(("running", &r.recording, &r.asked)),
        }
    }

    /// Whether it is still the fetch or start that `stop` gives up.
    fn is_of(&self, stop: &Arc<AtomicBool>) -> bool {
        match self {
            State::Fetching(f) => Arc::ptr_eq(&f.stop, stop),
            State::Starting(s) => Arc::ptr_eq(&s.stop, stop),
            State::None | State::Running(_) | State::Failed { .. } => false,
        }
    }
}

/// A recording being mirrored from the site's library, before the desk can start on it.
struct Fetch {
    recording: String,
    /// The mirror's bytes here so far.
    progress: Arc<mirror::Progress>,
    /// Set to give it up (stopped, or another asked for).
    stop: Arc<AtomicBool>,
}

/// A desk whose process is on its way up: its API doesn't answer yet.
struct Start {
    recording: String,
    /// The recording as it was asked for (its item's id, or its name).
    asked: String,
    /// Set to give it up.
    stop: Arc<AtomicBool>,
}

/// The mirror a desk was started on: how it is doing, and what ends it (with the desk).
struct Hold {
    /// The library was away: the copy fetched before is played as it is, nothing is
    /// mirrored, only what the desk makes is sent once the library is back.
    away: bool,
    progress: Arc<mirror::Progress>,
    stop: Arc<AtomicBool>,
}

/// The running desk.
struct Run {
    child: Child,
    recording: String,
    /// The recording as it was asked for (its item's id, or its name).
    asked: String,
    dir: PathBuf,
    port: u16,
    lan_port: u16,
    key: String,
    beside_live: bool,
    /// The mirror it plays, when the recording came from the site's library.
    mirror: Option<Hold>,
    /// Its folder isn't discarded until the desk has ended.
    _in_use: kept::Held,
    /// Keeps the thread that started it ([`spawn_held`]) until the desk has ended.
    _hold: std::sync::mpsc::Sender<()>,
}

impl Drop for Run {
    /// The desk ends with what holds it (stopped, or the Node ending), then its mirror (so
    /// the versions stored in the library are sent back last as the desk left them).
    fn drop(&mut self) {
        end(&mut self.child);
        if let Some(m) = &self.mirror {
            m.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// What a start asks for besides the recording.
#[derive(Clone, Default)]
struct Wanted {
    /// A sound card to listen on (a name from `idn mixer --list-cards`, or "default").
    card_out: Option<String>,
    /// Samples a block.
    block: Option<u64>,
    /// Its name in its API.
    name: Option<String>,
}

impl Wanted {
    fn of(v: &Value) -> Wanted {
        let text = |k: &str| {
            v[k].as_str()
                .map(str::to_owned)
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
        };
        Wanted {
            card_out: text("card_out"),
            block: v["block"]
                .as_u64()
                .filter(|b| [32, 64, 128, 256].contains(b)),
            name: text("name"),
        }
    }
}

/// The desk's command line: on `dir`, its exports into `exports` on this machine (or, when
/// asked, into the media library at `library`), on its own ports, its key read from
/// [`KEY_VAR`].
fn arguments(
    dir: &Path,
    exports: &Path,
    library: Option<&Path>,
    w: &Wanted,
    mirror: bool,
    port: u16,
    lan_port: u16,
) -> Vec<String> {
    let mut a = vec![
        "mixer".to_owned(),
        "--offline".into(),
        dir.to_string_lossy().into_owned(),
        "--exports".into(),
        exports.to_string_lossy().into_owned(),
        "--name".into(),
        w.name.clone().unwrap_or_else(|| "Offline desk".into()),
        "--port".into(),
        port.to_string(),
        "--lan-port".into(),
        lan_port.to_string(),
        "--lan-password-env".into(),
        KEY_VAR.into(),
    ];
    if let Some(l) = library {
        a.extend(["--library".into(), l.to_string_lossy().into_owned()]);
    }
    if let Some(c) = &w.card_out {
        a.extend(["--card-out".into(), c.clone()]);
    }
    if let Some(b) = w.block {
        a.extend(["--block".into(), b.to_string()]);
    }
    // (A mirror kept here: the desk asks before it makes an edit list.)
    if mirror {
        a.push("--mirror".into());
    }
    a
}

/// Whether something answers on this machine's port `port`.
fn listening(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(200),
    )
    .is_ok()
}

/// Ends the desk: asked first (its settings are saved as it goes; this lets an export's
/// encoder end with it), then stopped with what it started.
fn end(child: &mut Child) {
    // (Ended already, by itself or here: nothing to signal.)
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: kill takes no pointers; the child is ours and not yet waited for.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let until = Instant::now() + END_WITHIN;
        while Instant::now() < until {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    idn_common::cmd::kill_all(child);
    let _ = child.wait();
}

/// The desk `child` until its API answers on `port` (true), or until it is given up: ended
/// then (false). One that ends by itself, or isn't up within [`UP_WITHIN`]: why.
fn wait_up(child: &mut Child, port: u16, given_up: &dyn Fn() -> bool) -> Result<bool, String> {
    let until = Instant::now() + UP_WITHIN;
    loop {
        if given_up() {
            end(child);
            return Ok(false);
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "the offline desk didn't start ({status}); its log (idn-mixer) says why"
            ));
        }
        if listening(port) {
            return Ok(true);
        }
        if Instant::now() > until {
            end(child);
            return Err("the offline desk didn't open its API in time".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The `idn` program the desk is started with, as IDN's helper of that name
/// (`idn_common::paths::helper`): a host program's, else its own program, in IDN's programs
/// folder only.
fn idn_program() -> Result<idn_common::paths::Helper, Refusal> {
    let mut idn = idn_common::paths::helper("idn");
    if idn.before.is_empty() {
        idn.program = idn_common::supervisor::Supervisor::idn_next_to_me();
    }
    let there = if idn.before.is_empty() {
        idn.program.is_file()
    } else {
        idn.found()
    };
    if !there {
        return Err(Code::OutsideFailed.why(format!(
            "the idn program isn't in IDN's programs folder on this machine ({}): the offline desk is its `idn mixer`",
            idn.program.display()
        )));
    }
    Ok(idn)
}

/// Starts `cmd` from a thread of its own that stays until the sender returned is
/// dropped. (On Linux a child asked to end with its parent is signalled when the
/// *thread* that started it ends: started from a short-lived one, a fetch's or a
/// request's, the desk was ended the moment it was up.)
fn spawn_held(mut cmd: Command) -> std::io::Result<(Child, std::sync::mpsc::Sender<()>)> {
    let (started, child) = std::sync::mpsc::channel();
    let (hold, held) = std::sync::mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("offline-desk".into())
        .spawn(move || {
            let _ = started.send(cmd.spawn());
            let _ = held.recv();
        })?;
    child
        .recv()
        .map_err(|_| std::io::Error::other("the Node is ending"))?
        .map(|c| (c, hold))
}

/// A mirror's progress as the desk's answer tells it: `{"done", "size", "following"}`
/// and, when a track `session.json` names isn't at the source, `"missing"` (the files'
/// names: the desk plays without them).
fn mirror_json(p: &mirror::Progress) -> Value {
    let mut v = json!({
        "done": p.done.load(Ordering::Relaxed),
        "size": p.size.load(Ordering::Relaxed),
        "following": p.following.load(Ordering::Relaxed),
    });
    let missing = p.missing.lock_ok().clone();
    if !missing.is_empty() {
        v["missing"] = json!(missing);
    }
    v
}

/// The recordings this Node fetched for its offline desk, in its state folder.
fn fetched_root(state: &Path) -> PathBuf {
    state.join("offline-desk").join("recordings")
}

/// Where the offline desk's exports stored on this machine go, in the Node's state
/// folder `state`: never the media folder (an export there would be an item of the
/// library; one is stored in the library only when asked).
fn exports_root(state: &Path) -> PathBuf {
    state.join("offline-desk").join("exports")
}

impl NodeCore {
    /// The machine's offline desk asked for, stopped or told (§N.49). `v`:
    /// `{"recording": NAME | library item id, "start": true, "card_out"?, "block"?,
    /// "name"?}` starts one on the recording, answered at once: `starting` (or `fetching`),
    /// and the caller asks again until it is `running` or `failed` (the same recording
    /// again: the first one's answer; another meanwhile: refused); `{"start": false}` stops
    /// it, one still starting too;
    /// `{"discard": FOLDER | "all"}` removes unsent work for good, a folder as `unsent`
    /// lists it or every one (the answer adds `"discarded"`, what was removed); none of
    /// these: how it is. `local`: asked by a program on this machine, which may name a
    /// recording's folder by `path` too.
    ///
    /// The answer: `{"state": "none" | "fetching" | "starting" | "running" | "failed",
    /// "recording", …}`; running: `"port"` (its API on this machine), `"lan_port"` (HTTPS, from the
    /// network), `"address"`, `"key"` (this run's password for `POST /api/v1/login`
    /// there; the site's desk tokens are taken too), `"beside_live"` and, while it plays a
    /// mirror not yet whole (or one a track never came to), `"mirror": {"done", "size",
    /// "following", "missing"?}`; fetching: `"done"` and `"size"` bytes, `"following"` and
    /// `"missing"`?; failed: `"error"`. `missing`: the tracks the recording's manifest
    /// names that its source doesn't have (their files' names): the desk starts without
    /// them, at most [`mirror::MISSING_WAIT`] after the others are ready.
    ///
    /// In every state, `"unsent": [{"recording", "folder", "files"}]` when recordings
    /// fetched here (but the one running) have mix versions or edit lists the library
    /// doesn't have: they stay in that folder until it has, or until they are discarded.
    pub fn offline_desk(&self, v: &Value, local: bool) -> Result<Value, Refusal> {
        if let Some(which) = v.get("discard") {
            if v.get("start").is_some() {
                return Err("discard and start are two requests: ask one at a time".into());
            }
            return self.offline_desk_discard(which);
        }
        match v["start"].as_bool() {
            None => Ok(self.offline_desk_now()),
            Some(false) => {
                self.offline_desk_stop();
                Ok(self.offline_desk_now())
            }
            Some(true) => self.offline_desk_start(v, local),
        }
    }

    /// How the offline desk is, and what the library doesn't have yet of what was made on
    /// it before.
    fn offline_desk_now(&self) -> Value {
        let mut v = self.offline_desk_state();
        let running = v["folder"].as_str().map(PathBuf::from);
        let left = kept::left_in(&fetched_root(self.state_dir()), running.as_deref());
        if !left.is_empty() {
            v["unsent"] = left.iter().map(kept::Left::json).collect();
        }
        v
    }

    /// Unsent work removed for good, with its folder: `which` a folder as `unsent` lists it,
    /// or `"all"` for every one listed. Only what the list has at this moment is ever
    /// removed; the running desk's folder is refused. One being sent, or whose desk is
    /// starting or ending, is waited for ([`DISCARD_WAIT`]), then refused with nothing
    /// removed. The answer: how the desk is, and `"discarded"`, what was removed as
    /// `unsent` had it.
    fn offline_desk_discard(&self, which: &Value) -> Result<Value, Refusal> {
        let folder = match which.as_str() {
            Some("all") => None,
            Some(f) if !f.is_empty() => Some(f),
            _ => return Err("discard: a folder as `unsent` lists it, or \"all\"".into()),
        };
        let root = fetched_root(self.state_dir());
        let until = Instant::now() + DISCARD_WAIT;
        let done = loop {
            let running = self.offline_desk_state()["folder"]
                .as_str()
                .map(PathBuf::from);
            if let Some(_alone) = self.offline.moving.try_lock_ok()
                && let Some(done) =
                    kept::discard(&root, folder, running.as_deref(), &self.offline.in_use)?
            {
                break done;
            }
            if Instant::now() >= until {
                return Err(Code::Busy.why(
                    "unsent work is being sent to the library, or an offline desk is starting or ending on it: nothing was discarded, ask again",
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        for left in &done.gone {
            self.log(&format!(
                "offline desk on {:?}: unsent work discarded, {} file(s): {}",
                left.recording,
                left.files.len(),
                left.files.join(", ")
            ));
            self.problem_events.emit(
                "offline_desk_discarded",
                "info",
                "Mix versions or edit lists made on the offline desk that were not in the site's library were discarded on this machine.",
                left.json(),
            );
        }
        if !done.failed.is_empty() {
            let why = done.failed.join("; ");
            self.log(&format!(
                "offline desk: unsent work not wholly discarded: {why}"
            ));
            return Err(Code::Internal.why(format!("not wholly discarded: {why}")));
        }
        let mut v = self.offline_desk_now();
        v["discarded"] = done.gone.iter().map(kept::Left::json).collect();
        Ok(v)
    }

    /// The desk's state (a desk that ended by itself: failed, with its status).
    fn offline_desk_state(&self) -> Value {
        let mut now = self.offline.now.lock_ok();
        now.settle();
        match &*now {
            State::None => json!({ "state": "none" }),
            State::Fetching(f) => {
                let mut v = mirror_json(&f.progress);
                v["state"] = json!("fetching");
                v["recording"] = json!(f.recording);
                v
            }
            State::Starting(s) => json!({
                "state": "starting",
                "recording": s.recording,
            }),
            State::Running(r) => {
                let mut v = json!({
                    "state": "running",
                    "recording": r.recording,
                    "folder": r.dir.to_string_lossy(),
                    "port": r.port,
                    "lan_port": r.lan_port,
                    "address": self.offline_desk_address(),
                    "key": r.key,
                    "beside_live": r.beside_live,
                });
                // (As long as the mirror goes on, or a track named never came.)
                if let Some(m) = r.mirror.as_ref().filter(|m| !m.away).map(|m| &m.progress) {
                    let missing = !m.missing.lock_ok().is_empty();
                    if missing || !m.whole.load(Ordering::Relaxed) {
                        v["mirror"] = mirror_json(m);
                    }
                }
                v
            }
            State::Failed { recording, error } => json!({
                "state": "failed",
                "recording": recording,
                "error": error,
            }),
        }
    }

    /// The address the site reaches this machine's programs at ("" when it has none
    /// yet).
    fn offline_desk_address(&self) -> String {
        let s = self.settings();
        s.server
            .as_deref()
            .and_then(|sv| idn_open_protocol::discovery::ds::server_addr(sv).ok())
            .and_then(|a| idn_common::net::local_addr_towards(a.ip()))
            .or_else(|| s.interface.as_deref().and_then(|i| i.parse().ok()))
            .or_else(idn_common::net::outgoing_ip)
            .map(|a| a.to_string())
            .unwrap_or_default()
    }

    /// Stops the desk, or gives up its start or the fetch; a failure told is forgotten.
    /// One that was starting is gone when this returns.
    fn offline_desk_stop(&self) {
        let (was, turn) = {
            let mut now = self.offline.now.lock_ok();
            // (A start asked for right after waits for this one's end.)
            let turn = self.offline.turning.try_lock_ok();
            (std::mem::take(&mut *now), turn)
        };
        match was {
            State::Running(r) => {
                let name = r.recording.clone();
                drop(r);
                drop(turn);
                self.log(&format!("offline desk on {name:?} stopped"));
            }
            State::Starting(s) => {
                s.stop.store(true, Ordering::Relaxed);
                drop(turn);
                // (The thread that starts it ends it: not waited for longer than that takes,
                // as another start may have its turn by then.)
                let until = Instant::now() + END_WITHIN + Duration::from_secs(1);
                while self.offline.turning.try_lock_ok().is_none() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(50));
                }
                self.log(&format!(
                    "offline desk on {:?} stopped while it was starting",
                    s.recording
                ));
            }
            State::Fetching(f) => f.stop.store(true, Ordering::Relaxed),
            State::None | State::Failed { .. } => {}
        }
    }

    /// Takes the machine's one desk for a start on the recording called `names` (its name,
    /// or as it was asked for): `next` is its state from here on, looked at and set under
    /// one lock. False: that recording's is there already, its answer is the asker's too;
    /// another recording's: refused.
    fn offline_desk_claim(&self, names: [&str; 2], next: State) -> Result<bool, Refusal> {
        let mut now = self.offline.now.lock_ok();
        now.settle();
        if let Some((doing, name, asked)) = now.busy() {
            if names.iter().any(|n| *n == name || *n == asked) {
                return Ok(false);
            }
            return Err(Code::InUse.why(format!(
                "an offline desk is {doing} on this machine already (recording {name:?}): stop it first (start: false)"
            )));
        }
        *now = next;
        Ok(true)
    }

    /// The start or fetch that `stop` gives up ended with `error`: said, unless it was given
    /// up (the desk is another's by then, or nobody's).
    fn offline_desk_failed(&self, stop: &Arc<AtomicBool>, error: String) {
        let recording = {
            let mut now = self.offline.now.lock_ok();
            if !now.is_of(stop) {
                return;
            }
            let recording = now.busy().map_or("", |(_, name, _)| name).to_owned();
            *now = State::Failed {
                recording: recording.clone(),
                error: error.clone(),
            };
            recording
        };
        self.log(&format!("offline desk on {recording:?}: {error}"));
    }

    fn offline_desk_start(&self, v: &Value, local: bool) -> Result<Value, Refusal> {
        let asked = v["recording"].as_str().unwrap_or("");
        let path = v["path"].as_str().filter(|_| local);
        if asked.is_empty() && path.is_none() {
            return Err("recording: a recording's name or its library item's id".into());
        }
        let wanted = Wanted::of(v);
        let here = self.offline_desk_folder(asked, path);
        // A copy fetched before is mirrored again while the machine is in a site (the
        // recording may have grown, and its versions stored in the library go back).
        let fetched = here
            .as_ref()
            .is_some_and(|(_, d)| d.starts_with(fetched_root(self.state_dir())));
        match here {
            Some((name, dir)) if !(fetched && self.enrollment().is_some()) => {
                self.offline_desk_here(asked, name, dir, wanted)?;
            }
            before => self.offline_desk_fetch(asked, wanted, before)?,
        }
        Ok(self.offline_desk_now())
    }

    /// Starts the desk on the recording `name` in `dir` on this machine, on a thread of its
    /// own: its API takes seconds to answer, longer than an asker waits.
    fn offline_desk_here(
        &self,
        asked: &str,
        name: String,
        dir: PathBuf,
        w: Wanted,
    ) -> Result<(), Refusal> {
        let me = self.me.get().cloned().ok_or_else(ending)?;
        let stop = Arc::new(AtomicBool::new(false));
        let start = Start {
            recording: name.clone(),
            asked: if asked.is_empty() {
                name.clone()
            } else {
                asked.to_owned()
            },
            stop: stop.clone(),
        };
        if !self.offline_desk_claim([&name, asked], State::Starting(start))? {
            return Ok(());
        }
        let begun = idn_program().and_then(|_| {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("offline-desk-start".into())
                .spawn(move || {
                    if let Some(me) = me.upgrade()
                        && let Err(e) = me.offline_desk_run(&name, &dir, &w, None, &stop)
                    {
                        me.offline_desk_failed(&stop, e);
                    }
                })
                .map_err(Refusal::from)
        });
        // (Refused at once: nothing was started.)
        begun
            .map(|_| ())
            .inspect_err(|_| self.offline_desk_release(&stop))
    }

    /// The start or fetch that `stop` gives up never began: the desk is free again.
    fn offline_desk_release(&self, stop: &Arc<AtomicBool>) {
        let mut now = self.offline.now.lock_ok();
        if now.is_of(stop) {
            *now = State::None;
        }
    }

    /// The recording's name and folder on this machine: a folder a local program named,
    /// the library's item by its id, or by name in the library's recordings, the desk's
    /// own recordings folder, and those fetched before (whole: a mirror cut short still
    /// carries the growing mark).
    fn offline_desk_folder(&self, asked: &str, path: Option<&str>) -> Option<(String, PathBuf)> {
        let named = |d: PathBuf| {
            let n = d.file_name()?.to_string_lossy().into_owned();
            recording::is_recording(&d).then_some((n, d))
        };
        if let Some(p) = path {
            return named(PathBuf::from(p));
        }
        if let Some(d) = self.media.index().and_then(|s| s.recording_dir(asked).ok()) {
            return named(d);
        }
        let name = lib::safe_file_name(asked).filter(|n| n == asked)?;
        [
            self.media.dir().join(recording::FOLDER),
            idn_common::paths::program_dir("mixer").join("recordings"),
        ]
        .into_iter()
        .find_map(|root| named(root.join(&name)))
        .or_else(|| {
            let d = fetched_root(self.state_dir()).join(&name);
            if d.join(recording::LOCK).exists() {
                return None;
            }
            named(d)
        })
    }

    /// Starts the desk on the recording in `dir` (one still being made too: the desk
    /// follows it, idn-mixer.md §M.36), and returns once its API answers, or once it was given
    /// up by `stop` and has ended; the state is `starting` when this is called. `mirror`: the
    /// mirror it is, kept going while the desk runs.
    fn offline_desk_run(
        &self,
        name: &str,
        dir: &Path,
        w: &Wanted,
        mirror: Option<Hold>,
        stop: &Arc<AtomicBool>,
    ) -> Result<(), String> {
        // (Not discarded from here on; one discarded just before is gone.)
        let in_use = self.offline.in_use.hold(dir);
        if !dir.is_dir() {
            return Err(format!("the recording's folder {} is gone", dir.display()));
        }
        // (One given up or stopped just before has ended first.)
        let _one = self.offline.turning.lock_ok();
        let given_up = || stop.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed);
        if given_up() {
            return Ok(());
        }
        let idn = idn_program().map_err(|e| e.text)?;
        let (port, lan_port) = (
            idn_common::ports::OFFLINE_DESK,
            idn_common::ports::OFFLINE_DESK_LAN,
        );
        if listening(port) {
            return Err(format!(
                "port {port} is taken on this machine (an offline desk started another way?)"
            ));
        }
        let exports = exports_root(self.state_dir());
        std::fs::create_dir_all(&exports)
            .map_err(|e| format!("the exports folder {}: {e}", exports.display()))?;
        let beside_live =
            listening(idn_common::ports::DESK) || listening(idn_common::ports::NET_DESK);
        let key = idn_web::HandOff::random().key_hex();
        let mut cmd = idn.command();
        // (The media folder is the library exports are stored in when asked, when it is
        // the site's, as for the live desk's recordings.)
        let library = self.media.library().then(|| self.media.dir());
        let args = arguments(
            dir,
            &exports,
            library.as_deref(),
            w,
            mirror.as_ref().is_some_and(|m| !m.away),
            port,
            lan_port,
        );
        cmd.args(args)
            .env(KEY_VAR, &key)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        idn_common::cmd::own_group(&mut cmd);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: between fork and exec only prctl, a plain system call (safe
            // there), on the child itself: it ends if the Node goes without stopping it
            // (signalled when the thread that started it ends: `spawn_held`).
            unsafe {
                cmd.pre_exec(|| {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let (mut child, hold) =
            spawn_held(cmd).map_err(|e| format!("{}: {e}", idn.program.display()))?;
        // (Windows: in the Node's job, so it ends with the Node however the Node ends. A
        // killed Node left its offline desk running, holding its ports.)
        #[cfg(windows)]
        idn_common::supervisor::in_job(&child);
        if !wait_up(&mut child, port, &given_up)? {
            return Ok(());
        }
        let mut run = Box::new(Run {
            child,
            recording: name.to_owned(),
            asked: name.to_owned(),
            dir: dir.to_owned(),
            port,
            lan_port,
            key,
            beside_live,
            mirror,
            _in_use: in_use,
            _hold: hold,
        });
        {
            let mut now = self.offline.now.lock_ok();
            match &*now {
                State::Starting(s) if Arc::ptr_eq(&s.stop, stop) => {
                    run.asked.clone_from(&s.asked);
                }
                // (Given up as it came up: it ends here.)
                _ => return Ok(()),
            }
            *now = State::Running(run);
        }
        self.log(&format!(
            "offline desk started on {name:?} ({}), API port {port}",
            dir.display()
        ));
        if beside_live {
            self.problem_events.emit(
                "offline_desk_beside_live",
                "warning",
                "An offline desk was started on the live desk's machine: its work takes processor time beside the live desk.",
                json!({ "recording": name }),
            );
        }
        Ok(())
    }

    /// Mirrors recording `asked` (its library item's id, or its name) from the site's
    /// library and starts the desk on the mirror ([`keep_mirror`]). Its progress and its
    /// end are in [`offline_desk_now`](Self::offline_desk_now)'s answer. `before`: a
    /// whole copy fetched before, played as it is when the library can't be reached.
    fn offline_desk_fetch(
        &self,
        asked: &str,
        w: Wanted,
        before: Option<(String, PathBuf)>,
    ) -> Result<(), Refusal> {
        let missing = || format!("no recording {asked:?} on this machine");
        let e = self
            .enrollment()
            .ok_or_else(|| Code::NotFound.why(format!("{}, and it isn't in a site", missing())))?;
        // (The thread holds the Node only while it uses it: a Node that ends drops its
        // desk, which stops the mirror.)
        let me = self.me.get().cloned().ok_or_else(ending)?;
        let progress = Arc::new(mirror::Progress::default());
        let stop = Arc::new(AtomicBool::new(false));
        let fetch = State::Fetching(Fetch {
            recording: asked.to_owned(),
            progress: progress.clone(),
            stop: stop.clone(),
        });
        let name = before.as_ref().map_or(asked, |(n, _)| n.as_str());
        if !self.offline_desk_claim([name, asked], fetch)? {
            return Ok(());
        }
        let (asked, given_up) = (asked.to_owned(), stop.clone());
        std::thread::Builder::new()
            .name("offline-desk-mirror".into())
            .spawn(move || {
                let r = keep_mirror(&me, &e, &asked, &w, before, &progress, &stop);
                if let Err(error) = r
                    && let Some(me) = me.upgrade()
                {
                    me.offline_desk_failed(&stop, error);
                }
            })
            .map(|_| ())
            .map_err(|e| {
                self.offline_desk_release(&given_up);
                e.into()
            })
    }

    /// Work made on the offline desk that the library doesn't have, said: in the log and as
    /// the event `offline_desk_unsent`.
    fn offline_desk_unsent(&self, left: &kept::Left) {
        self.log(&format!(
            "offline desk on {:?}: not in the library yet: {}; kept in {}",
            left.recording,
            left.files.join(", "),
            left.folder.display()
        ));
        self.problem_events.emit(
            "offline_desk_unsent",
            "warning",
            "Mix versions or edit lists made on the offline desk are not in the site's library yet: they are kept on this machine and sent when their recording, or another, is opened here with the library there.",
            left.json(),
        );
    }

    /// `<offline_desk json="{…}" [to="MACHINE"]/>` from a program here: this machine's
    /// offline desk ([`offline_desk`](Self::offline_desk)), or with `to` (a machine of
    /// the site, by name or fingerprint) that machine's, asked over the site.
    pub(super) fn req_offline_desk(&self, rq: &Req<'_>) -> Element {
        let text = rq.m.attr("json").unwrap_or("{}");
        let v: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => return rq.error(Code::BadRequest, &format!("json: {e}")),
        };
        let r = match rq.m.attr("to").filter(|t| !t.is_empty()) {
            None => self.offline_desk(&v, true),
            Some(to) => self.offline_desk_on(to, &v),
        };
        match r {
            Ok(v) => rq.ok().with_attr("json", &v.to_string()),
            Err(e) => rq.refused(e),
        }
    }

    /// Machine `to`'s offline desk (a machine of the site, by name or fingerprint), asked
    /// over the site as [`offline_desk`](Self::offline_desk) is here (this machine named:
    /// its own, asked here). Its answer's `address` is the one to reach its `lan_port` at.
    pub fn offline_desk_on(&self, to: &str, v: &Value) -> Result<Value, Refusal> {
        // This machine by its own name or fingerprint: its own desk (the site's list of
        // machines is of the others).
        let me = self.enrollment().map(|e| e.name().to_owned());
        if to == self.fingerprint() || me.as_deref() == Some(to) {
            return self.offline_desk(v, true);
        }
        let ch = self
            .member
            .read_ok()
            .channel
            .clone()
            .ok_or_else(|| Code::NoSite.why("this machine isn't in a site"))?;
        let peer = ch
            .devices()
            .into_iter()
            .find(|d| d.fingerprint == to || d.name == to)
            .ok_or_else(|| Code::NotFound.why(format!("no machine {to:?} in the site")))?;
        // (A recording's folder on the asker's disk means nothing there.)
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut() {
            o.remove("path");
        }
        match ch.request(&peer.fingerprint, KIND, v.to_string().as_bytes(), ASK) {
            Ok(Reply::Ok(b)) => serde_json::from_slice(&b)
                .map_err(|e| Code::Internal.why(format!("{}'s answer: {e}", peer.name))),
            Ok(Reply::Error(e)) => Err(refused_there(&e)),
            Ok(Reply::Unknown) => Err(Code::Unsupported.why(format!(
                "{} doesn't start offline desks (an IDN Node from before them)",
                peer.name
            ))),
            Ok(Reply::Refused) => Err(Code::MachineRefused.why(format!("{} refused", peer.name))),
            Err(e) => Err(crate::refused::of_peer(&e).why(format!("{}: {e}", peer.name))),
        }
    }

    /// [`KIND`] from a machine of the site (the file channel's request). Refused: the reason
    /// as `{"error", "code"}` ([`refused_there`] reads it).
    pub(crate) fn offline_desk_asked(&self, payload: &[u8]) -> Reply {
        let v: Value = match serde_json::from_slice(payload) {
            Ok(v) => v,
            Err(e) => return said_there(format!("json: {e}")),
        };
        match self.offline_desk(&v, false) {
            Ok(v) => Reply::Ok(v.to_string().into_bytes()),
            Err(e) => said_there(e),
        }
    }
}

/// The Node is ending: nothing is started any more.
fn ending() -> Refusal {
    Code::NotRunning.why("ending")
}

/// A refusal for the machine that asked over the site.
fn said_there(why: impl Into<Refusal>) -> Reply {
    Reply::Error(String::from_utf8_lossy(&crate::refused::link_payload(why)).into_owned())
}

/// What another machine's Node refused with ([`said_there`]).
fn refused_there(said: &str) -> Refusal {
    Refusal::read(said.as_bytes(), Code::MachineRefused)
}

/// How long a name stays held for the desk that asked about it before it has the list
/// open: time to make it. The library is then told what is open here, without it.
const CLAIM_FOR: Duration = Duration::from_secs(2);

/// The mirror's whole life (§N.49), on its own thread: the recording found in the site's
/// library, taken until every track has its first seconds here, the desk started on it,
/// then kept up with the recording (one still being made: until it is finished) while the
/// desk's versions stored in the library go back, until the desk stops (`stop`) or the Node
/// ends. `before`: a whole copy fetched before, played as it is when the library can't be
/// reached (what the desk makes is sent once it can: [`send_when_back`]). Recordings fetched
/// before make room, their unsent work sent first or kept ([`kept::make_room`]).
fn keep_mirror(
    node: &Weak<NodeCore>,
    e: &Arc<idn_open_protocol::trust::Enrollment>,
    asked: &str,
    w: &Wanted,
    before: Option<(String, PathBuf)>,
    progress: &Arc<mirror::Progress>,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    let ended = || stop.load(Ordering::Relaxed) || node.strong_count() == 0;
    let log = |line: &str| {
        if let Some(n) = node.upgrade() {
            n.log(line);
        }
    };
    let unsent = |left: &kept::Left| {
        if let Some(n) = node.upgrade() {
            n.offline_desk_unsent(left);
        }
    };
    // (The mirror before this one ends first: its last send is of the same folders.)
    let (folders, moving, in_use) = {
        let n = node.upgrade().ok_or("ending")?;
        let o = &n.offline;
        (o.folders.clone(), o.moving.clone(), o.in_use.clone())
    };
    let _alone = loop {
        match folders.try_lock() {
            Ok(g) => break g,
            Err(std::sync::TryLockError::Poisoned(g)) => break g.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) if ended() => return Ok(()),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    // The desk started (the Node's state the desk's, unless stopped meanwhile).
    let run = |name: &str, dir: &Path, hold: Option<Hold>| -> Result<(), String> {
        let n = node.upgrade().ok_or("ending")?;
        {
            let mut now = n.offline.now.lock_ok();
            // (Given up meanwhile.)
            if !now.is_of(stop) {
                return Ok(());
            }
            *now = State::Starting(Start {
                recording: name.to_owned(),
                asked: asked.to_owned(),
                stop: stop.clone(),
            });
        }
        n.offline_desk_run(name, dir, w, hold, stop)
    };
    let (library, id, name) = match (find_in_library(e, asked), before) {
        (Ok(found), _) => found,
        (Err(x), Some((name, dir))) => {
            // (The library away: the copy here played as it is.)
            log(&format!(
                "offline desk on {asked:?}: {x}; the copy fetched before is played"
            ));
            let hold = Hold {
                away: true,
                progress: progress.clone(),
                stop: stop.clone(),
            };
            // (Until the last send: the desk has ended by then.)
            let _in_use = in_use.hold(&dir);
            run(&name, &dir, Some(hold))?;
            send_when_back(e, &name, &dir, &log, &ended);
            if let Some(left) = kept::Left::of(&dir) {
                unsent(&left);
            }
            return Ok(());
        }
        (Err(x), None) => return Err(x),
    };
    let root = fetched_root(node.upgrade().ok_or("ending")?.state_dir());
    let library = Arc::new(library);
    // (One kept: other recordings fetched before removed, what the library doesn't have of
    // them sent first.)
    let item = kept::Item {
        id: id.clone(),
        name: name.clone(),
    };
    let mut send = |old: &Path, of: &str| -> Result<(), String> {
        if ended() {
            return Err("stopped".into());
        }
        let mut puts = mirror::Puts::begun(old).ok_or("what was sent before can't be read")?;
        let src = mirror::LibrarySource::new(library.clone(), of);
        let name = kept::Item::of(old).map_or_else(|| of.to_owned(), |i| i.name);
        let mut theirs = BTreeMap::new();
        hold_lists(&src, old, &[], &mut theirs)?;
        send_back(&src, &mut puts, old, &name, &[], &theirs, true, &log)
    };
    // (No unsent work is discarded while it is sent; nor this recording's until its mirror
    // has done its last send.)
    let (dir, left, _in_use) = {
        let _moving = moving.lock_ok();
        let (dir, left) = kept::make_room(&root, &item, &mut send, &log)?;
        let held = in_use.hold(&dir);
        (dir, left, held)
    };
    left.iter().for_each(&unsent);
    let mut m = mirror::Mirror::new(
        mirror::LibrarySource::new(library.clone(), &id),
        &dir,
        progress.clone(),
    );
    // (A list deleted here just before an earlier mirror ended is not taken back: the
    // library is told at the first send.)
    m.had_here(mirror::Puts::taken_away(&dir));
    m.begin()?;
    // (Fresh while the mirror goes on, whatever its reads take: the desk follows it.)
    let _marked = mirror::KeepMarked::start(&dir, progress.clone());
    let (listed, taken) = m.desk_files_listed();
    let mut puts = mirror::Puts::resume(&dir, &listed, &taken);
    // (Without it nobody could tell later what the desk made here.)
    if !dir.join(mirror::SENT).is_file() {
        return Err(format!("{}: can't be written", dir.display()));
    }
    let pause = |open: Option<&[String]>| {
        let until = Instant::now() + mirror::POLL;
        while Instant::now() < until && !ended() {
            std::thread::sleep(Duration::from_millis(50));
            // (No waiting once the desk asks about a list, or opens or lets go of one:
            // the library is told, and asked, at once.)
            if open
                .is_some_and(|o| !recording::asked(&dir).is_empty() || recording::locked(&dir) != o)
            {
                break;
            }
        }
    };
    while !m.ready() {
        if ended() {
            return Err("stopped".into());
        }
        if !m.step()? {
            pause(None);
        }
    }
    run(
        &name,
        &dir,
        Some(Hold {
            away: false,
            progress: progress.clone(),
            stop: stop.clone(),
        }),
    )?;
    // The edit lists open on other machines (name → machine), as the library last said,
    // each marked here for the desk; and what was last said to the library.
    let mut theirs: BTreeMap<String, String> = BTreeMap::new();
    let mut said: Option<(Vec<String>, Instant)> = None;
    // When a name was last held for a desk that asked about it: said again without it
    // soon after, so one the desk didn't make after all (refused, or made on this
    // machine only) is another machine's to make.
    let mut claimed: Option<Instant> = None;
    let mut logged = String::new();
    let mut once = |line: String| {
        if line != logged {
            log(&line);
            logged = line;
        }
    };
    let mut failing = false;
    loop {
        let last = ended();
        // The lists the desk asks about before it makes or opens one: the library's
        // files listed now, and each name held for this machine if nobody has it.
        let asked = recording::asked(&dir);
        if !asked.is_empty() {
            m.look_now();
        }
        let more = match m.step() {
            Ok(more) => {
                failing = false;
                more
            }
            // (Said once, tried again each time: the desk plays what is here meanwhile.)
            Err(x) => {
                if !failing {
                    log(&format!("offline desk on {name:?}: the mirror: {x}"));
                }
                failing = true;
                false
            }
        };
        // (A version or edit list taken away at the library is no longer the recording's
        // here; one taken from it is in step with it.)
        puts.dropped(&dir, &m.take_dropped());
        for (f, copy) in m.take_fetched() {
            puts.fetched(&dir, &f, copy);
        }
        // The library told which edit lists the desk here has open, as soon as that
        // changes and again while it lasts; those open elsewhere marked for the desk.
        let open = recording::locked(&dir);
        let changed = said.as_ref().is_none_or(|(o, _)| *o != open);
        let again = changed
            || !asked.is_empty()
            || claimed.is_some_and(|at| at.elapsed() >= CLAIM_FOR)
            || said
                .as_ref()
                .is_none_or(|(_, at)| at.elapsed() >= mirror::PUT_EVERY);
        if changed {
            puts.hurry();
        }
        if again || last {
            let mut wanted = open.clone();
            wanted.extend(asked.iter().filter(|n| !open.contains(n)).cloned());
            let now_open = if last { &[][..] } else { &wanted[..] };
            // (The library away: the marks here run out by themselves.)
            if let Err(x) = hold_lists(m.source(), &dir, now_open, &mut theirs) {
                once(format!("offline desk on {name:?}: {x}"));
            }
            said = Some((open.clone(), Instant::now()));
            claimed = (!asked.is_empty()).then(Instant::now);
        }
        // (Answered: the desk finds the mark of a list open elsewhere, and the list
        // when the library has it; with the library away, what is here.)
        for n in &asked {
            recording::ask_done(&dir, n);
        }
        m.keep_only(puts.busy(&dir, &open));
        if puts.due() || last {
            let sent = send_back(
                m.source(),
                &mut puts,
                &dir,
                &name,
                &open,
                &theirs,
                last,
                &log,
            );
            if let Err(x) = sent {
                once(format!(
                    "offline desk on {name:?}: a mix version or edit list not sent back: {x}"
                ));
            }
        }
        // (The desk stopped: its versions and edit lists stored in the library as it
        // left them, its lists let go.)
        if last {
            break;
        }
        if !more {
            pause(Some(&open));
        }
    }
    for n in theirs.keys() {
        recording::hold_clear(&dir, n);
    }
    if let Some(left) = kept::Left::of(&dir) {
        unsent(&left);
    }
    Ok(())
}

/// The library told which edit lists of the recording in `dir` are `open` on this machine;
/// those open on other machines (`theirs`: name → machine) marked there for the desk.
fn hold_lists(
    src: &mirror::LibrarySource,
    dir: &Path,
    open: &[String],
    theirs: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let now: BTreeMap<String, String> = src
        .hold(open)?
        .into_iter()
        .filter(|(_, _, mine)| !mine)
        .map(|(n, by, _)| (n, by))
        .collect();
    for n in theirs.keys().filter(|n| !now.contains_key(*n)) {
        recording::hold_clear(dir, n);
    }
    for (n, by) in &now {
        recording::hold_mark(dir, n, by);
    }
    *theirs = now;
    Ok(())
}

/// The desk's files in `dir` changed since they were last sent, sent to the library
/// ([`mirror::Puts::send`]). `last`: nothing is sent after this, so a list kept under a new
/// name (changed here and in the library) goes at once too.
#[allow(clippy::too_many_arguments)]
fn send_back(
    src: &mirror::LibrarySource,
    puts: &mut mirror::Puts,
    dir: &Path,
    name: &str,
    open: &[String],
    theirs: &BTreeMap<String, String>,
    last: bool,
    log: &dyn Fn(&str),
) -> Result<(), String> {
    let held: BTreeSet<String> = theirs.keys().cloned().collect();
    let mut put = |f: &str, b: Option<&[u8]>, from: mirror::From| src.put(f, b, from);
    let mut look = |f: &str| src.copy(f);
    for _ in 0..if last { 3 } else { 1 } {
        let sent = puts.send(dir, open, &held, &mut put, &mut look)?;
        for (was, kept) in &sent.aside {
            log(&format!(
                "offline desk on {name:?}: the edit list {was} was changed here \
                 and in the library: this machine's is kept as {kept}"
            ));
        }
        if sent.aside.is_empty() {
            break;
        }
    }
    Ok(())
}

/// While a desk plays the copy in `dir` with the library away, and once more when it stops:
/// what the desk makes there sent as soon as the library answers, and the edit lists open
/// here and elsewhere told as on a mirror. Nothing is taken from the library.
fn send_when_back(
    e: &Arc<idn_open_protocol::trust::Enrollment>,
    name: &str,
    dir: &Path,
    log: &dyn Fn(&str),
    ended: &dyn Fn() -> bool,
) {
    let (Some(item), Some(mut puts)) = (kept::Item::of(dir), mirror::Puts::begun(dir)) else {
        return;
    };
    let mut src: Option<mirror::LibrarySource> = None;
    let mut theirs: BTreeMap<String, String> = BTreeMap::new();
    let mut said = String::new();
    let mut tried = Instant::now();
    loop {
        let last = ended();
        if last || tried.elapsed() >= mirror::PUT_EVERY {
            if src.is_none() {
                src = lib::Library::find(e.clone(), Duration::from_secs(5))
                    .ok()
                    .map(|l| mirror::LibrarySource::new(Arc::new(l), &item.id));
            }
            if let Some(s) = &src {
                let open = recording::locked(dir);
                let sent = hold_lists(s, dir, &open, &mut theirs)
                    .and_then(|()| send_back(s, &mut puts, dir, name, &open, &theirs, last, log));
                if let Err(x) = sent {
                    if x != said {
                        log(&format!(
                            "offline desk on {name:?}: a mix version or edit list not sent back: {x}"
                        ));
                        said = x;
                    }
                    // (Looked for again: it may be on another machine by then.)
                    src = None;
                }
            }
            tried = Instant::now();
        }
        if last {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for n in theirs.keys() {
        recording::hold_clear(dir, n);
    }
}

/// Recording `asked` (an item's id, or a recording's name) in the site's library: the
/// library, the recording's item id and its name as a folder's.
fn find_in_library(
    e: &Arc<idn_open_protocol::trust::Enrollment>,
    asked: &str,
) -> Result<(lib::Library, String, String), String> {
    let missing = || format!("no recording {asked:?} on this machine or in the site's library");
    let library = lib::Library::find(e.clone(), Duration::from_secs(5)).map_err(|x| {
        format!("no recording {asked:?} on this machine, and no library found in the site ({x})")
    })?;
    let item = match library.item(asked) {
        Ok(i) => i,
        Err(_) => library
            .catalog_of(&[recording::KIND])
            .map_err(|x| format!("the library's catalog: {x}"))?
            .items
            .into_iter()
            .find(|i| i.name() == asked)
            .ok_or_else(missing)?,
    };
    if item.kind != recording::KIND {
        return Err(format!("{asked:?} isn't a recording"));
    }
    let name = lib::safe_file_name(item.name()).ok_or_else(missing)?;
    Ok((library, item.id, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desk_is_started_on_its_own_ports_with_its_key_out_of_sight() {
        let w = Wanted::of(&json!({"card_out": "default", "block": 64, "name": "Mix room"}));
        let a = arguments(
            Path::new("/r/Sunday"),
            &exports_root(Path::new("/s")),
            Some(Path::new("/m")),
            &w,
            true,
            1,
            2,
        );
        let has = |k: &str, v: &str| a.windows(2).any(|p| p[0] == k && p[1] == v);
        let exports = exports_root(Path::new("/s")).to_string_lossy().into_owned();
        assert!(
            a[0] == "mixer" && has("--offline", "/r/Sunday") && has("--exports", exports.as_str())
        );
        assert!(has("--library", "/m"));
        assert!(has("--port", "1") && has("--lan-port", "2"));
        assert!(has("--card-out", "default") && has("--block", "64"));
        assert!(has("--name", "Mix room"));
        // The key by its variable's name only.
        assert!(has("--lan-password-env", KEY_VAR));
        // On a mirror: said so.
        assert!(a.iter().any(|x| x == "--mirror"));
        // Nothing asked for: no card, the usual name.
        let a = arguments(
            Path::new("r"),
            Path::new("e"),
            None,
            &Wanted::default(),
            false,
            1,
            2,
        );
        assert!(
            !a.iter().any(|x| x == "--card-out"
                || x == "--block"
                || x == "--library"
                || x == "--mirror")
        );
        assert!(
            a.windows(2)
                .any(|p| p[0] == "--name" && p[1] == "Offline desk")
        );
    }

    /// A Node with no site, its own state folder.
    fn node(name: &str) -> (idn_common::testing::TempDir, Arc<NodeCore>) {
        let dir = idn_common::testing::TempDir::new(name);
        let mut s = crate::server::Settings::defaults();
        s.auto_site = false;
        s.save(&dir.join(crate::server::SETTINGS_FILE)).unwrap();
        let core = NodeCore::start(dir.path()).unwrap();
        (dir, core)
    }

    #[test]
    fn none_runs_until_one_is_asked_for_and_a_stop_is_always_taken() {
        let (_dir, core) = node("idn-node-offline-desk-none");
        assert_eq!(
            core.offline_desk(&json!({}), true).unwrap()["state"],
            "none"
        );
        assert_eq!(
            core.offline_desk(&json!({"start": false}), false).unwrap()["state"],
            "none"
        );
        // Over the site's channel: the same answer, and bad JSON said.
        assert_eq!(
            core.offline_desk_asked(b"{}"),
            Reply::Ok(json!({"state": "none"}).to_string().into_bytes())
        );
        let Reply::Error(said) = core.offline_desk_asked(b"{") else {
            panic!("taken");
        };
        // The machine that asked reads the refusal with its code.
        let there = refused_there(&said);
        assert_eq!(there.code, Code::BadRequest);
        assert!(there.text.starts_with("json: "), "{there}");
        assert_eq!(refused_there("no"), Code::MachineRefused.why("no"));
    }

    #[test]
    fn a_recording_that_is_nowhere_is_refused_with_why() {
        let (dir, core) = node("idn-node-offline-desk-missing");
        let e = core
            .offline_desk(&json!({"recording": "Sunday", "start": true}), true)
            .unwrap_err()
            .text;
        assert!(e.contains("Sunday") && e.contains("isn't in a site"), "{e}");
        let e = core
            .offline_desk(&json!({"start": true}), true)
            .unwrap_err()
            .text;
        assert!(e.contains("recording"), "{e}");
        // A folder that is no recording, and a path from another machine: not taken.
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let ask = json!({"path": plain.to_string_lossy(), "start": true});
        assert!(core.offline_desk(&ask, true).is_err());
        assert!(core.offline_desk(&ask, false).is_err());
        assert_eq!(
            core.offline_desk(&json!({}), true).unwrap()["state"],
            "none"
        );
        // Another machine's asked with no site: said.
        let e = core.offline_desk_on("BOOTH", &json!({})).unwrap_err().text;
        assert!(e.contains("isn't in a site"), "{e}");
    }

    #[test]
    fn a_recording_is_found_by_name_where_recordings_are_kept() {
        let (_dir, core) = node("idn-node-offline-desk-find");
        let at = core.media.dir().join(recording::FOLDER).join("Sunday");
        std::fs::create_dir_all(&at).unwrap();
        assert!(core.offline_desk_folder("Sunday", None).is_none());
        std::fs::write(at.join(recording::SESSION), b"{}").unwrap();
        let (name, dir) = core.offline_desk_folder("Sunday", None).unwrap();
        assert_eq!((name.as_str(), dir), ("Sunday", at.clone()));
        // By its folder too, for a program here; never a path as a name.
        let by_path = core.offline_desk_folder("", Some(&at.to_string_lossy()));
        assert_eq!(by_path.unwrap().1, at);
        assert!(core.offline_desk_folder("../Sunday", None).is_none());
        assert!(
            core.offline_desk_folder(&at.to_string_lossy(), None)
                .is_none()
        );
        // One fetched before: found once whole, not while its mirror was cut short (it
        // still carries the growing mark, however old).
        let fetched = fetched_root(core.state_dir()).join("Monday");
        std::fs::create_dir_all(&fetched).unwrap();
        std::fs::write(fetched.join(recording::SESSION), b"{}").unwrap();
        recording::mark_growing(&fetched).unwrap();
        assert!(core.offline_desk_folder("Monday", None).is_none());
        recording::clear_growing(&fetched).unwrap();
        assert_eq!(core.offline_desk_folder("Monday", None).unwrap().1, fetched);
    }

    /// Work the library doesn't have is told in every answer, with where it is.
    #[test]
    fn unsent_work_of_a_fetched_recording_is_told() {
        let (_dir, core) = node("idn-node-offline-desk-unsent");
        let at = fetched_root(core.state_dir()).join("Sunday");
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join(recording::SESSION), b"{}").unwrap();
        mirror::Puts::new(&at);
        let now = || core.offline_desk(&json!({}), true).unwrap();
        assert!(now().get("unsent").is_none());
        std::fs::write(at.join("mix.mine.jsonl"), b"made here").unwrap();
        let v = now();
        assert_eq!(v["state"], "none");
        assert_eq!(
            v["unsent"],
            json!([{
                "recording": "Sunday",
                "folder": at.to_string_lossy(),
                "files": ["mix.mine.jsonl"],
            }])
        );
    }

    /// A recording fetched before with a mix version the library doesn't have.
    fn unsent(core: &NodeCore, name: &str) -> PathBuf {
        let at = fetched_root(core.state_dir()).join(name);
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join(recording::SESSION), b"{}").unwrap();
        mirror::Puts::new(&at);
        std::fs::write(at.join("mix.mine.jsonl"), b"made here").unwrap();
        at
    }

    /// The `offline_desk_discarded` events so far: each one's recording.
    fn discarded_events(core: &NodeCore) -> Vec<String> {
        let (l, _, _) = core.problem_events.since_numbered(0);
        l.iter()
            .filter(|(_, e)| e["event"] == "offline_desk_discarded")
            .map(|(_, e)| e["recording"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn unsent_work_of_one_folder_is_discarded() {
        let (_dir, core) = node("idn-node-offline-desk-discard-one");
        let (sunday, monday) = (unsent(&core, "Sunday"), unsent(&core, "Monday"));
        let v = core
            .offline_desk(&json!({"discard": sunday.to_string_lossy()}), true)
            .unwrap();
        assert_eq!(v["state"], "none");
        assert_eq!(
            v["discarded"],
            json!([{
                "recording": "Sunday",
                "folder": sunday.to_string_lossy(),
                "files": ["mix.mine.jsonl"],
            }])
        );
        assert_eq!(v["unsent"].as_array().unwrap().len(), 1);
        assert_eq!(v["unsent"][0]["recording"], "Monday");
        assert!(!sunday.exists() && monday.join("mix.mine.jsonl").is_file());
        assert_eq!(discarded_events(&core), ["Sunday"]);
        // Gone for good, and not there to discard again.
        assert!(!core.state_dir().join("offline-desk/discarded").exists());
        assert!(
            core.offline_desk(&json!({"discard": sunday.to_string_lossy()}), true)
                .is_err()
        );
    }

    #[test]
    fn all_unsent_work_is_discarded_and_nothing_else() {
        let (_dir, core) = node("idn-node-offline-desk-discard-all");
        let (sunday, monday) = (unsent(&core, "Sunday"), unsent(&core, "Monday"));
        // A copy with nothing unsent isn't in the list: it stays.
        let whole = unsent(&core, "Tuesday");
        std::fs::remove_file(whole.join("mix.mine.jsonl")).unwrap();
        // Asked by another machine of the site as by a program here.
        let Reply::Ok(b) = core.offline_desk_asked(br#"{"discard": "all"}"#) else {
            panic!("refused");
        };
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["discarded"].as_array().unwrap().len(), 2);
        assert!(v.get("unsent").is_none(), "{v}");
        assert!(!sunday.exists() && !monday.exists() && whole.is_dir());
        assert_eq!(discarded_events(&core), ["Monday", "Sunday"]);
        // Nothing left: said, no error.
        let v = core.offline_desk(&json!({"discard": "all"}), true).unwrap();
        assert_eq!(v["discarded"], json!([]));
    }

    #[test]
    fn a_folder_not_in_the_unsent_list_is_never_discarded() {
        let (dir, core) = node("idn-node-offline-desk-discard-other");
        let sunday = unsent(&core, "Sunday");
        let whole = unsent(&core, "Tuesday");
        std::fs::remove_file(whole.join("mix.mine.jsonl")).unwrap();
        // (With files of its own nobody sent, but not one of the fetched recordings.)
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        mirror::Puts::new(&outside);
        std::fs::write(outside.join("mix.mine.jsonl"), b"other").unwrap();
        for f in [
            whole.to_string_lossy().into_owned(),
            outside.to_string_lossy().into_owned(),
            "Sunday".into(),
            format!("{}/../Sunday", sunday.display()),
            fetched_root(core.state_dir())
                .to_string_lossy()
                .into_owned(),
        ] {
            let e = core
                .offline_desk(&json!({"discard": f}), true)
                .unwrap_err()
                .text;
            assert!(e.contains("unsent"), "{f}: {e}");
        }
        for bad in [json!(""), json!(true), json!(null), json!([])] {
            assert!(core.offline_desk(&json!({"discard": bad}), true).is_err());
        }
        // With a start or stop in the same request: neither is done.
        let both = json!({"discard": "all", "start": false});
        assert!(core.offline_desk(&both, true).is_err());
        assert!(sunday.is_dir() && whole.is_dir() && outside.is_dir());
        assert!(discarded_events(&core).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_running_desks_folder_is_not_discarded() {
        let (_dir, core) = node("idn-node-offline-desk-discard-running");
        let (sunday, monday) = (unsent(&core, "Sunday"), unsent(&core, "Monday"));
        // (Any process that stays stands in for the desk.)
        let mut cmd = Command::new("sleep");
        cmd.arg("60");
        let (child, hold) = spawn_held(cmd).unwrap();
        *core.offline.now.lock_ok() = State::Running(Box::new(Run {
            child,
            recording: "Sunday".into(),
            asked: "Sunday".into(),
            dir: sunday.clone(),
            port: 1,
            lan_port: 2,
            key: String::new(),
            beside_live: false,
            mirror: None,
            _in_use: core.offline.in_use.hold(&sunday),
            _hold: hold,
        }));
        let ask = json!({"discard": sunday.to_string_lossy()});
        let e = core.offline_desk(&ask, true).unwrap_err().text;
        assert!(e.contains("running"), "{e}");
        // The others' are discarded beside it; its own isn't among them.
        let v = core.offline_desk(&json!({"discard": "all"}), true).unwrap();
        assert_eq!(v["state"], "running");
        assert_eq!(v["discarded"].as_array().unwrap().len(), 1);
        assert!(!monday.exists() && sunday.join("mix.mine.jsonl").is_file());
        // Stopped: it can be.
        core.offline_desk(&json!({"start": false}), true).unwrap();
        core.offline_desk(&ask, true).unwrap();
        assert!(!sunday.exists());
    }

    /// A start on `recording`, as [`State::Starting`], and what gives it up.
    fn starting(recording: &str) -> (State, Arc<AtomicBool>) {
        let stop = Arc::new(AtomicBool::new(false));
        let s = Start {
            recording: recording.into(),
            asked: "item-1".into(),
            stop: stop.clone(),
        };
        (State::Starting(s), stop)
    }

    /// One desk a machine, whoever asks at the same moment: the first start has it, the
    /// same recording's gets its answer, another's is refused.
    #[test]
    fn a_second_start_gets_the_firsts_answer_or_is_refused() {
        let (_dir, core) = node("idn-node-offline-desk-twice");
        let (first, stop) = starting("Sunday");
        assert!(core.offline_desk_claim(["Sunday", ""], first).unwrap());
        let now = core.offline_desk(&json!({}), true).unwrap();
        assert_eq!(now, json!({"state": "starting", "recording": "Sunday"}));
        // By its name or by its item's id.
        for names in [["Sunday", ""], ["item-1", "item-1"]] {
            let (again, other) = starting("Sunday");
            assert!(!core.offline_desk_claim(names, again).unwrap());
            assert!(!core.offline.now.lock_ok().is_of(&other));
        }
        let (monday, _) = starting("Monday");
        let e = core
            .offline_desk_claim(["Monday", "item-2"], monday)
            .unwrap_err()
            .text;
        assert!(e.contains("starting") && e.contains("Sunday"), "{e}");
        // Many at once: one has it.
        core.offline_desk_failed(&stop, "no".into());
        let won = std::thread::scope(|s| {
            let all: Vec<_> = (0..8)
                .map(|n| {
                    let core = &core;
                    s.spawn(move || {
                        let name = format!("Take {n}");
                        let (st, _) = starting(&name);
                        core.offline_desk_claim([&name, ""], st).is_ok()
                    })
                })
                .collect();
            all.into_iter()
                .map(|t| t.join().unwrap())
                .filter(|w| *w)
                .count()
        });
        assert_eq!(won, 1);
    }

    /// A stop while the desk starts gives the start up; what that start still says after it
    /// is not told of the next one.
    #[test]
    fn a_stop_gives_up_a_desk_that_is_starting() {
        let (_dir, core) = node("idn-node-offline-desk-stop-starting");
        let (first, stop) = starting("Sunday");
        assert!(core.offline_desk_claim(["Sunday", ""], first).unwrap());
        let v = core.offline_desk(&json!({"start": false}), true).unwrap();
        assert_eq!(v["state"], "none");
        assert!(stop.load(Ordering::Relaxed));
        // Given up before its process was started: none is.
        let w = Wanted::default();
        let dir = core.state_dir().to_owned();
        assert_eq!(
            core.offline_desk_run("Sunday", &dir, &w, None, &stop),
            Ok(())
        );
        let (next, its) = starting("Monday");
        assert!(core.offline_desk_claim(["Monday", ""], next).unwrap());
        core.offline_desk_failed(&stop, "ended".into());
        let now = || core.offline_desk(&json!({}), true).unwrap();
        assert_eq!(now()["state"], "starting");
        core.offline_desk_failed(&its, "no sound card".into());
        assert_eq!(
            now(),
            json!({"state": "failed", "recording": "Monday", "error": "no sound card"})
        );
    }

    /// A desk given up before its API answered is ended, one that ends by itself is said.
    #[cfg(unix)]
    #[test]
    fn a_desk_given_up_on_its_way_up_is_ended() {
        // (Nothing listens there once it is let go.)
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();
        let mut cmd = Command::new("sleep");
        cmd.arg("60");
        let (mut child, _hold) = spawn_held(cmd).unwrap();
        let since = Instant::now();
        let given_up = || since.elapsed() > Duration::from_millis(250);
        assert_eq!(wait_up(&mut child, port, &given_up), Ok(false));
        assert!(matches!(child.try_wait(), Ok(Some(_))));
        let (mut child, _hold) = spawn_held(Command::new("false")).unwrap();
        let e = wait_up(&mut child, port, &|| false).unwrap_err();
        assert!(e.contains("didn't start"), "{e}");
    }

    /// The whole way with the real program: started on a recording, its API answers
    /// and says it is an offline desk, the same asked again is the same run, another is
    /// refused, stopped it is gone. Needs the `idn` program built beside the tests' folder
    /// (`cargo build -p idn-cli`) and the offline desk's ports free: run by hand.
    #[test]
    #[ignore = "needs the idn program built, and the offline desk's ports"]
    fn the_real_desk_starts_answers_and_stops() {
        use std::io::{Read as _, Write as _};
        let programs = std::env::current_exe().unwrap();
        let programs = programs.parent().unwrap().parent().unwrap().to_owned();
        assert!(
            programs.join(idn_common::paths::exe_name("idn")).is_file(),
            "no idn program in {}",
            programs.display()
        );
        idn_common::paths::set_programs_dir(programs);
        let (_dir, core) = node("idn-node-offline-desk-real");
        let rate = 48_000;
        for name in ["Sunday", "Monday"] {
            let at = core.media.dir().join(recording::FOLDER).join(name);
            std::fs::create_dir_all(&at).unwrap();
            let mut w = idn_common::wav::WavWriter::create(
                &at.join("01 Pastor.wav"),
                idn_common::pcm::Pcm::F32,
                1,
                rate,
            )
            .unwrap();
            w.write(&vec![0.1; rate as usize]).unwrap();
            w.sync().unwrap();
            let session = json!({"rate": rate, "started": "2026-01-01 10:00:00", "tracks": [
                {"channel": 1, "name": "Pastor", "input": 1, "file": "01 Pastor.wav"},
            ]});
            std::fs::write(at.join(recording::SESSION), session.to_string()).unwrap();
        }
        let ask = json!({"recording": "Sunday", "start": true});
        // Started from a thread that ends at once: answered at once, up soon, and it stays.
        let run = {
            let (core, ask) = (core.clone(), ask.clone());
            std::thread::spawn(move || core.offline_desk(&ask, false).unwrap())
                .join()
                .unwrap()
        };
        assert_eq!(run["state"], "starting", "{run}");
        let up = || core.offline_desk(&json!({}), false).unwrap();
        idn_common::testing::wait_for("the desk", UP_WITHIN, || up()["state"] != "starting");
        let run = up();
        assert_eq!(run["state"], "running", "{run}");
        std::thread::sleep(Duration::from_secs(1));
        let still = core.offline_desk(&json!({}), false).unwrap();
        assert_eq!(still["state"], "running", "{still}");
        assert_eq!(run["port"], idn_common::ports::OFFLINE_DESK);
        assert_eq!(run["key"].as_str().unwrap().len(), 64);
        // Its API, on this machine.
        let mut c =
            std::net::TcpStream::connect(("127.0.0.1", idn_common::ports::OFFLINE_DESK)).unwrap();
        c.write_all(
            b"GET /api/v1/state HTTP/1.1\r\nHost: 127.0.0.1:29226\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut answer = String::new();
        let _ = c.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer:.200}");
        assert!(answer.contains("\"offline\":true"), "{answer:.400}");
        // Its state is its own, and its exports go to the Node's state folder, not the
        // media folder.
        assert!(exports_root(core.state_dir()).is_dir());
        assert!(!core.media.dir().join("Exports").exists());
        // The same again: the same run; another: refused.
        assert_eq!(core.offline_desk(&ask, false).unwrap()["key"], run["key"]);
        let e = core
            .offline_desk(&json!({"recording": "Monday", "start": true}), false)
            .unwrap_err()
            .text;
        assert!(e.contains("already"), "{e}");
        // Stopped: gone, its port free again.
        let s = core.offline_desk(&json!({"start": false}), false).unwrap();
        assert_eq!(s["state"], "none");
        assert!(!listening(idn_common::ports::OFFLINE_DESK));
    }

    #[test]
    fn what_is_asked_for_can_not_add_arguments() {
        let w = Wanted::of(&json!({"card_out": "--no-lan", "block": 100, "name": ""}));
        assert!(w.card_out.is_none() && w.block.is_none() && w.name.is_none());
    }
}
