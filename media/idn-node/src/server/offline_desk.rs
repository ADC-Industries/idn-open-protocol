//! The offline desk this machine's Node starts on a recording (idn-mixer.md §M.33,
//! idn-node.md §N.49): an `idn mixer --offline` process with its own state folder and
//! its own API ports, asked for by a program here (`<offline_desk>`) or by a machine of
//! the site over the file channel ([`KIND`]). One per machine. A recording this machine
//! doesn't hold is fetched from the site's library first, into the Node's state folder.

use super::NodeCore;
use super::requests::Req;
use idn_common::sync::{LockOk as _, RwLockOk as _};
use idn_library::{self as lib, recording};
use idn_open_protocol::channel::Reply;
use idn_open_protocol::xml::Element;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// This machine's offline desk: none, the recording on its way here, the desk running,
/// or why the last one asked for didn't start.
#[derive(Default)]
pub(crate) struct OfflineDesk {
    now: std::sync::Mutex<State>,
}

#[derive(Default)]
enum State {
    #[default]
    None,
    Fetching(Fetch),
    Running(Box<Run>),
    Failed {
        recording: String,
        error: String,
    },
}

/// A recording being fetched from the site's library.
struct Fetch {
    recording: String,
    /// Bytes here so far, of `size`.
    done: Arc<AtomicU64>,
    size: Arc<AtomicU64>,
    /// Set to give it up (stopped, or another asked for).
    stop: Arc<AtomicBool>,
}

/// The running desk.
struct Run {
    child: Child,
    recording: String,
    dir: PathBuf,
    port: u16,
    lan_port: u16,
    key: String,
    beside_live: bool,
    /// Keeps the thread that started it ([`spawn_held`]) until the desk has ended.
    _hold: std::sync::mpsc::Sender<()>,
}

impl Drop for Run {
    /// The desk ends with what holds it (stopped, or the Node ending).
    fn drop(&mut self) {
        end(&mut self.child);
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

/// The desk's command line: on `dir`, its exports into `exports`, on its own ports, its
/// key read from [`KEY_VAR`].
fn arguments(dir: &Path, exports: &Path, w: &Wanted, port: u16, lan_port: u16) -> Vec<String> {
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
    if let Some(c) = &w.card_out {
        a.extend(["--card-out".into(), c.clone()]);
    }
    if let Some(b) = w.block {
        a.extend(["--block".into(), b.to_string()]);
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

/// The recordings this Node fetched for its offline desk, in its state folder.
fn fetched_root(state: &Path) -> PathBuf {
    state.join("offline-desk").join("recordings")
}

impl NodeCore {
    /// The machine's offline desk asked for, stopped or told (§N.49). `v`:
    /// `{"recording": NAME | library item id, "start": true, "card_out"?, "block"?,
    /// "name"?}` starts one on the recording (the same recording again: the running
    /// one's answer; another while one runs: refused); `{"start": false}` stops it;
    /// neither: how it is. `local`: asked by a program on this machine, which may name a
    /// recording's folder by `path` too.
    ///
    /// The answer: `{"state": "none" | "fetching" | "running" | "failed", "recording",
    /// …}`; running: `"port"` (its API on this machine), `"lan_port"` (HTTPS, from the
    /// network), `"address"`, `"key"` (this run's password for `POST /api/v1/login`
    /// there; the site's desk tokens are taken too) and `"beside_live"`; fetching:
    /// `"done"` and `"size"` bytes; failed: `"error"`.
    pub fn offline_desk(&self, v: &Value, local: bool) -> Result<Value, String> {
        match v["start"].as_bool() {
            None => Ok(self.offline_desk_now()),
            Some(false) => {
                self.offline_desk_stop();
                Ok(self.offline_desk_now())
            }
            Some(true) => self.offline_desk_start(v, local),
        }
    }

    /// How the offline desk is (a desk that ended by itself: failed, with its status).
    fn offline_desk_now(&self) -> Value {
        let mut now = self.offline.now.lock_ok();
        if let State::Running(r) = &mut *now
            && let Ok(Some(status)) = r.child.try_wait()
        {
            *now = State::Failed {
                recording: r.recording.clone(),
                error: format!("the offline desk ended ({status}); its log (idn-mixer) says why"),
            };
        }
        match &*now {
            State::None => json!({ "state": "none" }),
            State::Fetching(f) => json!({
                "state": "fetching",
                "recording": f.recording,
                "done": f.done.load(Ordering::Relaxed),
                "size": f.size.load(Ordering::Relaxed),
            }),
            State::Running(r) => json!({
                "state": "running",
                "recording": r.recording,
                "folder": r.dir.to_string_lossy(),
                "port": r.port,
                "lan_port": r.lan_port,
                "address": self.offline_desk_address(),
                "key": r.key,
                "beside_live": r.beside_live,
            }),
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

    /// Stops the desk, or gives up the fetch; a failure told is forgotten.
    fn offline_desk_stop(&self) {
        let was = std::mem::take(&mut *self.offline.now.lock_ok());
        match was {
            State::Running(r) => {
                let name = r.recording.clone();
                drop(r);
                self.log(&format!("offline desk on {name:?} stopped"));
            }
            State::Fetching(f) => f.stop.store(true, Ordering::Relaxed),
            State::None | State::Failed { .. } => {}
        }
    }

    fn offline_desk_start(&self, v: &Value, local: bool) -> Result<Value, String> {
        let asked = v["recording"].as_str().unwrap_or("");
        let path = v["path"].as_str().filter(|_| local);
        if asked.is_empty() && path.is_none() {
            return Err("recording: a recording's name or its library item's id".into());
        }
        let wanted = Wanted::of(v);
        // One per machine: the same again is answered, another refused.
        let busy = self.offline_desk_now();
        let here = self.offline_desk_folder(asked, path);
        let name = here.as_ref().map_or(asked.to_owned(), |(n, _)| n.clone());
        match busy["state"].as_str() {
            Some("running" | "fetching")
                if busy["recording"] == json!(name) || busy["recording"] == json!(asked) =>
            {
                return Ok(busy);
            }
            Some(s @ ("running" | "fetching")) => {
                return Err(format!(
                    "an offline desk is {s} on this machine already (recording {}): stop it first (start: false)",
                    busy["recording"]
                ));
            }
            _ => {}
        }
        match here {
            Some((name, dir)) => self.offline_desk_run(&name, &dir, &wanted)?,
            None => self.offline_desk_fetch(asked, wanted)?,
        }
        Ok(self.offline_desk_now())
    }

    /// The recording's name and folder on this machine: a folder a local program named,
    /// the library's item by its id, or by name in the library's recordings, the desk's
    /// own recordings folder, and those fetched before.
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
            fetched_root(self.state_dir()),
        ]
        .into_iter()
        .find_map(|root| named(root.join(&name)))
    }

    /// Starts the desk on the recording in `dir`.
    fn offline_desk_run(&self, name: &str, dir: &Path, w: &Wanted) -> Result<(), String> {
        if recording::growing(dir) {
            return Err(recording::GROWING.into());
        }
        let exe = idn_common::supervisor::Supervisor::idn_next_to_me();
        if !exe.is_file() {
            return Err(format!(
                "the idn program isn't in IDN's programs folder on this machine ({}): the offline desk is its `idn mixer`",
                exe.display()
            ));
        }
        let (port, lan_port) = (
            idn_common::ports::OFFLINE_DESK,
            idn_common::ports::OFFLINE_DESK_LAN,
        );
        if listening(port) {
            return Err(format!(
                "port {port} is taken on this machine (an offline desk started another way?)"
            ));
        }
        let exports = self.media.dir().join("Exports");
        let _ = crate::media::make_dir(&self.media.dir());
        std::fs::create_dir_all(&exports)
            .map_err(|e| format!("the exports folder {}: {e}", exports.display()))?;
        let beside_live =
            listening(idn_common::ports::DESK) || listening(idn_common::ports::NET_DESK);
        let key = idn_web::HandOff::random().key_hex();
        let mut cmd = Command::new(&exe);
        cmd.args(arguments(dir, &exports, w, port, lan_port))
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
        let (mut child, hold) = spawn_held(cmd).map_err(|e| format!("{}: {e}", exe.display()))?;
        // Up once its API answers; ended before that: said (its log has why).
        let until = Instant::now() + UP_WITHIN;
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "the offline desk didn't start ({status}); its log (idn-mixer) says why"
                ));
            }
            if listening(port) {
                break;
            }
            if Instant::now() > until {
                end(&mut child);
                return Err("the offline desk didn't open its API in time".into());
            }
            std::thread::sleep(Duration::from_millis(100));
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
        let run = Run {
            child,
            recording: name.to_owned(),
            dir: dir.to_owned(),
            port,
            lan_port,
            key,
            beside_live,
            _hold: hold,
        };
        // (One asked for at the same moment won: this one ends.)
        let mut now = self.offline.now.lock_ok();
        if matches!(*now, State::Running(_)) {
            drop(now);
            drop(run);
            return Err("an offline desk was started on this machine at the same moment".into());
        }
        *now = State::Running(Box::new(run));
        Ok(())
    }

    /// Fetches recording `asked` (its library item's id, or its name) from the site's
    /// library, then starts the desk on it. Its progress and its end are in
    /// [`offline_desk_now`](Self::offline_desk_now)'s answer.
    fn offline_desk_fetch(&self, asked: &str, w: Wanted) -> Result<(), String> {
        let missing = || format!("no recording {asked:?} on this machine");
        let e = self
            .enrollment()
            .ok_or_else(|| format!("{}, and it isn't in a site", missing()))?;
        let me = self
            .me
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or("ending")?;
        let (done, size, stop) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        *self.offline.now.lock_ok() = State::Fetching(Fetch {
            recording: asked.to_owned(),
            done: done.clone(),
            size: size.clone(),
            stop: stop.clone(),
        });
        let asked = asked.to_owned();
        std::thread::Builder::new()
            .name("offline-desk-fetch".into())
            .spawn(move || {
                let r = fetch(
                    &e,
                    &asked,
                    &fetched_root(me.state_dir()),
                    &done,
                    &size,
                    &stop,
                )
                .and_then(|(name, dir)| {
                    // (Given up meanwhile: nothing started.)
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    *me.offline.now.lock_ok() = State::None;
                    me.offline_desk_run(&name, &dir, &w)
                });
                if let Err(error) = r
                    && !stop.load(Ordering::Relaxed)
                {
                    me.log(&format!("offline desk on {asked:?}: {error}"));
                    *me.offline.now.lock_ok() = State::Failed {
                        recording: asked,
                        error,
                    };
                }
            })
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// `<offline_desk json="{…}" [to="MACHINE"]/>` from a program here: this machine's
    /// offline desk ([`offline_desk`](Self::offline_desk)), or with `to` (a machine of
    /// the site, by name or fingerprint) that machine's, asked over the site.
    pub(super) fn req_offline_desk(&self, rq: &Req<'_>) -> Element {
        let text = rq.m.attr("json").unwrap_or("{}");
        let v: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => return rq.error("bad", &format!("json: {e}")),
        };
        let r = match rq.m.attr("to").filter(|t| !t.is_empty()) {
            None => self.offline_desk(&v, true),
            Some(to) => self.offline_desk_on(to, &v),
        };
        match r {
            Ok(v) => rq.ok().with_attr("json", &v.to_string()),
            Err(e) => rq.error("failed", &e),
        }
    }

    /// Machine `to`'s offline desk (a machine of the site, by name or fingerprint), asked
    /// over the site as [`offline_desk`](Self::offline_desk) is here. Its answer's
    /// `address` is the one to reach its `lan_port` at.
    pub fn offline_desk_on(&self, to: &str, v: &Value) -> Result<Value, String> {
        let ch = self
            .member
            .read_ok()
            .channel
            .clone()
            .ok_or("this machine isn't in a site")?;
        let peer = ch
            .devices()
            .into_iter()
            .find(|d| d.fingerprint == to || d.name == to)
            .ok_or_else(|| format!("no machine {to:?} in the site"))?;
        // (A recording's folder on the asker's disk means nothing there.)
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut() {
            o.remove("path");
        }
        match ch.request(&peer.fingerprint, KIND, v.to_string().as_bytes(), ASK) {
            Ok(Reply::Ok(b)) => {
                serde_json::from_slice(&b).map_err(|e| format!("{}'s answer: {e}", peer.name))
            }
            Ok(Reply::Error(e)) => Err(e),
            Ok(Reply::Unknown) => Err(format!(
                "{} doesn't start offline desks (an IDN Node from before them)",
                peer.name
            )),
            Ok(Reply::Refused) => Err(format!("{} refused", peer.name)),
            Err(e) => Err(format!("{}: {e}", peer.name)),
        }
    }

    /// [`KIND`] from a machine of the site (the file channel's request).
    pub(crate) fn offline_desk_asked(&self, payload: &[u8]) -> Reply {
        let v: Value = match serde_json::from_slice(payload) {
            Ok(v) => v,
            Err(e) => return Reply::Error(format!("json: {e}")),
        };
        match self.offline_desk(&v, false) {
            Ok(v) => Reply::Ok(v.to_string().into_bytes()),
            Err(e) => Reply::Error(e),
        }
    }
}

/// Fetches recording `asked` (an item's id, or a recording's name) from the site's
/// library into `root`: its name and folder there. Files already here whole are kept (a
/// recording fetched before starts at once); other recordings fetched before are removed
/// first (one at a time is kept).
fn fetch(
    e: &Arc<idn_open_protocol::trust::Enrollment>,
    asked: &str,
    root: &Path,
    done: &AtomicU64,
    size: &AtomicU64,
    stop: &AtomicBool,
) -> Result<(String, PathBuf), String> {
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
    let files = library
        .recording_files(&item.id)
        .map_err(|x| format!("the recording's files: {x}"))?;
    if files.is_empty() {
        return Err(format!("recording {asked:?} has no files in the library"));
    }
    size.store(files.iter().map(|(_, n)| n).sum(), Ordering::Relaxed);
    let dir = root.join(&name);
    for old in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if old.path() != dir {
            let _ = std::fs::remove_dir_all(old.path());
        }
    }
    std::fs::create_dir_all(&dir).map_err(|x| format!("{}: {x}", dir.display()))?;
    let mut before = 0;
    for (file, bytes) in &files {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        // (A plain path inside the folder, whatever the library names.)
        if !lib::safe_name(file) {
            return Err(format!("the library names a file {file:?}: not taken"));
        }
        let to = dir.join(file);
        if let Some(p) = to.parent() {
            std::fs::create_dir_all(p).map_err(|x| format!("{}: {x}", p.display()))?;
        }
        if !std::fs::metadata(&to).is_ok_and(|m| m.is_file() && m.len() == *bytes) {
            library
                .recording_fetch(&item.id, file, &to, &mut |got, _| {
                    done.store(before + got, Ordering::Relaxed)
                })
                .map_err(|x| format!("fetching {file}: {x}"))?;
        }
        before += bytes;
        done.store(before, Ordering::Relaxed);
    }
    Ok((name, dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desk_is_started_on_its_own_ports_with_its_key_out_of_sight() {
        let w = Wanted::of(&json!({"card_out": "default", "block": 64, "name": "Mix room"}));
        let a = arguments(Path::new("/r/Sunday"), Path::new("/m/Exports"), &w, 1, 2);
        let has = |k: &str, v: &str| a.windows(2).any(|p| p[0] == k && p[1] == v);
        assert!(a[0] == "mixer" && has("--offline", "/r/Sunday") && has("--exports", "/m/Exports"));
        assert!(has("--port", "1") && has("--lan-port", "2"));
        assert!(has("--card-out", "default") && has("--block", "64"));
        assert!(has("--name", "Mix room"));
        // The key by its variable's name only.
        assert!(has("--lan-password-env", KEY_VAR));
        // Nothing asked for: no card, the usual name.
        let a = arguments(Path::new("r"), Path::new("e"), &Wanted::default(), 1, 2);
        assert!(!a.iter().any(|x| x == "--card-out" || x == "--block"));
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
        assert!(matches!(core.offline_desk_asked(b"{"), Reply::Error(_)));
    }

    #[test]
    fn a_recording_that_is_nowhere_is_refused_with_why() {
        let (dir, core) = node("idn-node-offline-desk-missing");
        let e = core
            .offline_desk(&json!({"recording": "Sunday", "start": true}), true)
            .unwrap_err();
        assert!(e.contains("Sunday") && e.contains("isn't in a site"), "{e}");
        let e = core
            .offline_desk(&json!({"start": true}), true)
            .unwrap_err();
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
        let e = core.offline_desk_on("BOOTH", &json!({})).unwrap_err();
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
        // Started from a thread that ends at once (as a fetch's does): it stays up.
        let run = {
            let (core, ask) = (core.clone(), ask.clone());
            std::thread::spawn(move || core.offline_desk(&ask, false).unwrap())
                .join()
                .unwrap()
        };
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
        // Its state is its own, and its exports go to the media folder.
        assert!(core.media.dir().join("Exports").is_dir());
        // The same again: the same run; another: refused.
        assert_eq!(core.offline_desk(&ask, false).unwrap()["key"], run["key"]);
        let e = core
            .offline_desk(&json!({"recording": "Monday", "start": true}), false)
            .unwrap_err();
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
