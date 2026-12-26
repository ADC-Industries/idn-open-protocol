//! CLAP and VST3 plugins for the IDN mixing desk (spec/extensions/idn-mixer.md §M.6),
//! hosted in a helper process, `idn-plugin-host`, so that a plugin that crashes takes
//! only itself down: the desk passes that sound on dry and starts the host again.
//!
//! The desk talks to the host over its standard input and output: JSON for control
//! (scan, chains, parameters, state) and blocks of float audio. Audio is pipelined: the
//! desk sends block *k* and takes the results for block *k − 1*, so it never waits on a
//! plugin; the cost is one block (2 ms) of latency, which the desk compensates for every
//! channel alike.
//!
//! The host program itself is a call too ([`main_with`]), for a host program that
//! carries IDN's helpers in its own executable (`idn_common::paths::set_helper_program`):
//! still always a process of its own.

use idn_common::paths::Helper;
use idn_common::supervisor::spawn_owned;
use idn_common::sync::LockOk as _;
mod program;
pub mod protocol;

pub use program::{main, main_with};

use protocol::{ChainAudio, Msg, RawFrame, json_bytes, read_frame, write_json, write_msg};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

// Where plugins live (the desk loads only from these, or its last scan's list).

fn env_paths(var: &str) -> Vec<PathBuf> {
    std::env::var_os(var)
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default()
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Where CLAP plugins live (the CLAP standard's list), then `CLAP_PATH`.
pub fn clap_dirs() -> Vec<PathBuf> {
    let mut d = env_paths("CLAP_PATH");
    if cfg!(windows) {
        d.extend(std::env::var_os("COMMONPROGRAMFILES").map(|p| PathBuf::from(p).join("CLAP")));
        d.extend(
            std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Programs/Common/CLAP")),
        );
    } else {
        d.extend(home().map(|h| h.join(".clap")));
        d.push("/usr/lib/clap".into());
        d.push("/usr/local/lib/clap".into());
    }
    d
}

/// Where VST3 plugins live (Steinberg's list), then `VST3_PATH`.
pub fn vst3_dirs() -> Vec<PathBuf> {
    let mut d = env_paths("VST3_PATH");
    if cfg!(windows) {
        d.extend(std::env::var_os("COMMONPROGRAMFILES").map(|p| PathBuf::from(p).join("VST3")));
        d.extend(
            std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Programs/Common/VST3")),
        );
    } else {
        d.extend(home().map(|h| h.join(".vst3")));
        d.push("/usr/lib/vst3".into());
        d.push("/usr/local/lib/vst3".into());
    }
    d
}

/// `path` is a plugin file in one of the plugin folders (CLAP's, VST3's, with `CLAP_PATH`
/// and `VST3_PATH`), not on the network: an insert's key comes from the desk's panel, and
/// loading a library runs its code.
///
/// A plugin is a file or a folder (a bundle: a VST3 on Linux, both on macOS). A relative
/// path is refused (the shared check in
/// `idn_common::fsutil`; it was taken against the working folder). A network path stays
/// refused even when a plugin folder is on the network.
pub fn in_plugin_folders(path: &str) -> bool {
    use idn_common::fsutil::{dir_inside, file_inside};
    if path.starts_with("\\\\") || path.starts_with("//") {
        return false;
    }
    let roots: Vec<PathBuf> = clap_dirs().into_iter().chain(vst3_dirs()).collect();
    let p = Path::new(path);
    file_inside(&roots, p, None).is_some() || dir_inside(&roots, p, None).is_some()
}

/// How long one plugin may take to be listed.
const LIST_ONE: Duration = Duration::from_secs(60);
/// A whole scan.
const SCAN_ALL: Duration = Duration::from_secs(300);

/// The plugins on this machine (with `extra` folders or files), listed by the host
/// program `program` with `--scan` in a process of its own: never the host running the
/// desk's chains, where a scan left every insert dry for its length and a plugin crashing
/// while listed took every chain down. A plugin that crashes or hangs while listed is
/// reported as such, and the scan goes on without it.
pub fn scan(program: &Helper, extra: &[String]) -> Result<Value, String> {
    let end = Instant::now() + SCAN_ALL;
    let mut out = Vec::new();
    // Listed already, or broken: left out when the scan starts again.
    let mut skip: Vec<String> = Vec::new();
    loop {
        let mut child = spawn_owned(&mut scan_command(program, extra))
            .map_err(|e| format!("{}: {e}", program.program.display()))?;
        {
            let mut w = child.stdin.take().expect("piped");
            let list: String = skip.iter().map(|s| format!("{s}\n")).collect();
            std::thread::spawn(move || {
                let _ = w.write_all(list.as_bytes());
            });
        }
        let stdout = child.stdout.take().expect("piped");
        let (tx, rx) = channel::<Value>();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for l in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&l)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let mut trying: Option<String> = None;
        let hung = loop {
            let left = end.saturating_duration_since(Instant::now()).min(LIST_ONE);
            match rx.recv_timeout(left) {
                Ok(v) if v["done"] == true => {
                    // Its end waited for 5 s at most (a plugin's code hanging as the
                    // process ends held the scan for good).
                    let until = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(Value::Array(out));
                }
                Ok(v) => {
                    if let Some(p) = v["trying"].as_str() {
                        skip.extend(trying.replace(p.to_owned()));
                    } else if v["entry"].is_object() {
                        out.push(v["entry"].clone());
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break true,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break false,
            }
        };
        let _ = child.kill();
        let _ = child.wait();
        let Some(p) = trying else {
            return Err("the plugin scan stopped".into());
        };
        let format = if p.to_ascii_lowercase().ends_with(".clap") {
            "clap"
        } else {
            "vst3"
        };
        let why = if hung {
            "didn't answer while being listed"
        } else {
            "crashed while being listed"
        };
        out.push(json!({"format": format, "path": p, "error": why}));
        skip.push(p);
        if Instant::now() >= end {
            out.push(json!({"error": "the scan took too long; some plugins weren't listed"}));
            return Ok(Value::Array(out));
        }
    }
}

/// `program --scan extra...`, its pipes made.
fn scan_command(program: &Helper, extra: &[String]) -> Command {
    let mut c = program.command();
    c.arg("--scan")
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    c
}

/// How the host program is started: `IDN_PLUGIN_HOST`, else IDN's helper
/// `idn-plugin-host` (`.exe` on Windows) in IDN's programs folder, or as the one program a
/// host set for its helpers (`idn_common::paths::helper`).
pub fn default_host_program() -> Helper {
    host_program_from(idn_common::switches::value("IDN_PLUGIN_HOST"))
}

/// [`default_host_program`] with `IDN_PLUGIN_HOST` given (the tests').
fn host_program_from(given: Option<String>) -> Helper {
    match given {
        Some(p) => host_program_at(p.into()),
        None => idn_common::paths::helper("idn-plugin-host"),
    }
}

/// The host program at `program`, given by its path: run as it is, with no arguments
/// before the host's own and nothing added to its environment.
pub fn host_program_at(program: PathBuf) -> Helper {
    Helper {
        program,
        before: Vec::new(),
        env: Vec::new(),
    }
}

/// A running plugin host.
pub struct Host {
    child: Mutex<Child>,
    out: SyncSender<Out>,
    pending: Arc<Mutex<HashMap<u64, Sender<Value>>>>,
    /// Audio results by block number (the last few), and a signal when one arrives.
    results: Results,
    alive: Arc<AtomicBool>,
    next_id: AtomicU64,
    /// Where the host's events go (`{"event": …}`: a plugin's window closed, a parameter
    /// moved in it).
    events: Arc<Mutex<Option<Sender<Value>>>>,
    /// The audio's shared memory, once the host has it mapped (else blocks go on the
    /// pipe). Set once, as the host starts: read with no lock by the desk's clock thread
    /// and the reader.
    shm: Arc<OnceLock<idn_common::shm::Region>>,
    /// The bytes of the block being submitted, kept: no allocation per block.
    block: Mutex<Vec<u8>>,
    /// Blocks' results the desk is done with ([`Host::recycle`]), back to the reader to
    /// be filled again.
    spent: SyncSender<Vec<ChainAudio>>,
}

/// A message on its way to the host. JSON is made into bytes by whoever sends it: a
/// plugin's state can be megabytes, and the thread that writes is real-time.
enum Out {
    Sound(Msg),
    Json(Vec<u8>),
}

type Results = Arc<(Mutex<BTreeMap<u64, Vec<ChainAudio>>>, Condvar)>;

/// Blocks' results handed back and waiting to be filled again, at most.
const SPENT_BLOCKS: usize = 4;

/// Messages waiting for the host's input at most, their room made once: an unbounded
/// queue made more on the desk's clock thread every 31 blocks. Full,
/// the host isn't reading: a block is dropped (late, as any), a request refused.
const OUT_MSGS: usize = 1024;

/// Keeps a block's results (the last few). Those too old are freed after the lock is let
/// go: the desk's clock thread waits on it.
fn keep(results: &Results, seq: u64, chains: Vec<ChainAudio>) {
    let stale = {
        let mut res = results.0.lock_ok();
        res.insert(seq, chains);
        trim_oldest(&mut res, 8)
    };
    results.1.notify_all();
    drop(stale);
}

/// Takes the oldest entries out of `res` until `keep` are left: the last one taken, to be
/// freed by the caller. (The map grows by one a block, so that is the only one; any
/// before it is freed here.)
fn trim_oldest<V>(res: &mut BTreeMap<u64, V>, keep: usize) -> Option<V> {
    let mut last = None;
    while res.len() > keep {
        last = res.pop_first().map(|(_, v)| v);
    }
    last
}

/// Why a request wasn't done ([`Host::request_told`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub error: String,
    /// The plugin of the chain it was refused for (from 0), where the host names one.
    pub index: Option<usize>,
    /// No answer in time, the host still running.
    pub late: bool,
}

impl From<&str> for Refused {
    fn from(error: &str) -> Refused {
        Refused {
            error: error.to_owned(),
            index: None,
            late: false,
        }
    }
}

impl Host {
    /// Starts the host program `program` ([`default_host_program`], [`host_program_at`]).
    pub fn spawn(program: &Helper) -> io::Result<Host> {
        // (Ends with this process, a crash included: its input closing ends it too.)
        let mut child = spawn_owned(&mut host_command(program))
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", program.program.display())))?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let alive = Arc::new(AtomicBool::new(true));
        let (tx, rx) = sync_channel::<Out>(OUT_MSGS);
        spawn_writer(stdin, rx, alive.clone())?;
        let pending: Arc<Mutex<HashMap<u64, Sender<Value>>>> = Arc::default();
        let results: Results = Arc::default();
        let events: Arc<Mutex<Option<Sender<Value>>>> = Arc::default();
        let host_events = events.clone();
        let shm: Arc<OnceLock<idn_common::shm::Region>> = Arc::default();
        let (spent, spent_rx) = sync_channel::<Vec<ChainAudio>>(SPENT_BLOCKS);
        let (answers, answers_rx) = channel::<RawFrame>();
        let told = {
            let (pending, results, alive) = (pending.clone(), results.clone(), alive.clone());
            std::thread::Builder::new()
                .name("idn-plugins-json".into())
                .spawn(move || {
                    while let Ok(f) = answers_rx.recv() {
                        let Ok(Msg::Json(v)) = f.parse() else {
                            // Not what the host writes: its pipe is broken, as when it ends.
                            alive.store(false, Ordering::Relaxed);
                            results.1.notify_all();
                            pending.lock_ok().clear();
                            return;
                        };
                        if v["event"].is_string() {
                            if let Some(tx) = events.lock_ok().as_ref() {
                                let _ = tx.send(v);
                            }
                        } else if let Some(tx) = v["id"]
                            .as_u64()
                            .and_then(|id| pending.lock_ok().remove(&id))
                        {
                            let _ = tx.send(v);
                        }
                    }
                })?
        };
        {
            let (pending, results, alive, shm) =
                (pending.clone(), results.clone(), alive.clone(), shm.clone());
            std::thread::Builder::new()
                .name("idn-plugins-rx".into())
                .spawn(move || {
                    // Every block's results come through here: real-time, as the desk's
                    // clock that takes them and the host's own threads. (It waits on the
                    // pipe for each; JSON is parsed on a thread of its own, above.)
                    idn_common::rt::audio_this_thread();
                    let mut r = BufReader::new(stdout);
                    // Kept between blocks.
                    let mut b: Vec<u8> = Vec::new();
                    while let Ok(frame) = read_frame(&mut r) {
                        if frame.is_json() {
                            // (Its thread gone: a message it couldn't read.)
                            if answers.send(frame).is_err() {
                                break;
                            }
                            continue;
                        }
                        match frame.parse() {
                            // (Taken above.)
                            Ok(Msg::Json(_)) => {}
                            Ok(Msg::Audio { seq, chains }) => keep(&results, seq, chains),
                            // In the shared memory: read out at once (the slot comes round
                            // again in SHM_SLOTS blocks), kept only if its stamp is this
                            // block's.
                            // (The length is the host's word: at most a slot, checked
                            // before anything is allocated.)
                            Ok(Msg::AudioShm { len, .. })
                                if len as usize > protocol::SHM_ITEM_BYTES => {}
                            Ok(Msg::AudioShm { seq, slot, len, .. }) => {
                                b.clear();
                                b.resize(len as usize, 0);
                                if let Some(r) = shm.get()
                                    && (slot as usize) < protocol::SHM_SLOTS
                                    && protocol::shm_get(
                                        r,
                                        protocol::shm_results(slot as usize),
                                        seq,
                                        &mut b,
                                    )
                                {
                                    // Into a block's results the desk handed back, if any
                                    // (made new each block, they were freed on its clock
                                    // thread).
                                    let mut chains = spent_rx.try_recv().unwrap_or_default();
                                    if protocol::parse_chains_into(&b, &mut chains)
                                        .is_ok_and(|s| s == seq)
                                    {
                                        keep(&results, seq, chains);
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    alive.store(false, Ordering::Relaxed);
                    results.1.notify_all();
                    // The answers that came are given out first.
                    drop(answers);
                    let _ = told.join();
                    // Whoever waits for an answer hears that there won't be one.
                    pending.lock_ok().clear();
                })?;
        }
        let host = Host {
            child: Mutex::new(child),
            out: tx,
            pending,
            results,
            alive,
            next_id: AtomicU64::new(1),
            events: host_events,
            shm,
            block: Mutex::default(),
            spent,
        };
        // The audio through shared memory (idn-mixer.md §M.6), when the host maps it: no
        // copies through the pipe. Else the pipe, as before.
        // (IDN_PLUGINS_NO_SHM=1: the pipe only, to compare or to rule it out.)
        let no_shm = idn_common::switches::on("IDN_PLUGINS_NO_SHM");
        if !no_shm
            && let Ok(r) = idn_common::shm::Region::create("idn-plugins", protocol::SHM_BYTES)
        {
            let asked = host.request(
                json!({
                    "cmd": "shm",
                    "name": r.name(),
                    "slots": protocol::SHM_SLOTS,
                    "slot_bytes": protocol::SHM_SLOT_BYTES,
                    "busy_chains": protocol::SHM_BUSY_CHAINS,
                }),
                Duration::from_secs(10),
            );
            if asked.is_ok() {
                let _ = host.shm.set(r);
            }
        }
        Ok(host)
    }

    /// The audio goes through shared memory (the host mapped it).
    pub fn shared_memory(&self) -> bool {
        self.shm.get().is_some()
    }

    /// The plugins the host's chain threads are in now, as they noted them in the shared
    /// memory ([`protocol::shm_busy`]). Read once the host has stopped: what was running
    /// when it crashed. Empty without shared memory.
    pub fn running_plugins(&self) -> Vec<protocol::Running> {
        let Some(r) = self.shm.get() else {
            return Vec::new();
        };
        (0..protocol::SHM_BUSY_CHAINS)
            .flat_map(|lane| [false, true].map(|main| protocol::shm_busy(lane, main)))
            .filter_map(|at| r.atomic_u64(at).map(|a| a.load(Ordering::Acquire)))
            .filter_map(protocol::busy_read)
            .collect()
    }

    /// The host's events from now on (the last caller gets them): `{"event":
    /// "editor_closed", "chain", "index"}` when the user closed a plugin's window,
    /// `{"event": "param", "chain", "index", "param", "value"}` when a parameter moved in
    /// it.
    pub fn events(&self) -> Receiver<Value> {
        let (tx, rx) = channel();
        *self.events.lock_ok() = Some(tx);
        rx
    }

    /// The host's process id.
    pub fn pid(&self) -> u32 {
        self.child.lock_ok().id()
    }

    /// Whether the host still runs.
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// A control request (`{"cmd": …}`), answered within `timeout`.
    pub fn request(&self, v: Value, timeout: Duration) -> Result<Value, String> {
        self.request_told(v, timeout).map_err(|e| e.error)
    }

    /// [`request`](Self::request), a refusal with what the host told of it.
    pub fn request_told(&self, mut v: Value, timeout: Duration) -> Result<Value, Refused> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        v["id"] = json!(id);
        let bytes = json_bytes(&v).map_err(|e| Refused::from(e.to_string().as_str()))?;
        let (tx, rx) = channel();
        self.pending.lock_ok().insert(id, tx);
        // Checked once the request is listed: the reader marks the host gone and then
        // empties the list, so a host that dies meanwhile is seen here or ends the wait
        // at once (checked before, a request listed just after the emptying waited out
        // its whole timeout).
        if !self.alive() {
            self.pending.lock_ok().remove(&id);
            return Err(Refused::from("the plugin host isn't running"));
        }
        // (Never waiting for room: a host that stopped reading would hold the caller.)
        if let Err(e) = self.out.try_send(Out::Json(bytes)) {
            self.pending.lock_ok().remove(&id);
            return Err(Refused::from(match e {
                TrySendError::Full(_) => "the plugin host isn't keeping up",
                TrySendError::Disconnected(_) => "the plugin host isn't running",
            }));
        }
        match rx.recv_timeout(timeout) {
            Ok(r) => match r["error"].as_str() {
                Some(e) => Err(Refused {
                    error: e.to_owned(),
                    index: r["index"].as_u64().map(|i| i as usize),
                    late: false,
                }),
                None => Ok(r),
            },
            Err(_) => {
                self.pending.lock_ok().remove(&id);
                Err(if self.alive() {
                    Refused {
                        late: true,
                        ..Refused::from("the plugin host didn't answer in time")
                    }
                } else {
                    Refused::from("the plugin host stopped")
                })
            }
        }
    }

    /// Sends a request without waiting for its answer (dropped when it comes).
    pub fn tell(&self, mut v: Value) {
        if let Some(o) = v.as_object_mut() {
            o.remove("id");
        }
        if let Ok(b) = json_bytes(&v) {
            let _ = self.out.try_send(Out::Json(b));
        }
    }

    /// Sends block `seq` of every chain's input; never blocks.
    pub fn submit(&self, seq: u64, chains: Vec<ChainAudio>) {
        self.submit_ref(seq, &chains);
    }

    /// [`submit`](Self::submit) from borrowed blocks: in shared memory nothing is
    /// allocated (the desk's clock thread keeps its buffers, the queue its room); only the
    /// pipe copies them. Never blocks.
    pub fn submit_ref(&self, seq: u64, chains: &[ChainAudio]) {
        self.submit_within(seq, chains, None);
    }

    /// [`submit_ref`](Self::submit_ref), the results waited for `within` this long from now:
    /// the host answers by then without the chains that aren't done. (It kept a time of its
    /// own, later than the desk's: one slow plugin, and every chain's results came too late.)
    pub fn submit_within(&self, seq: u64, chains: &[ChainAudio], within: Option<Duration>) {
        if let Some(r) = self.shm.get() {
            let mut b = self.block.lock_ok();
            b.clear();
            protocol::put_chains(&mut b, seq, chains);
            let slot = (seq % protocol::SHM_SLOTS as u64) as usize;
            if protocol::shm_put(r, protocol::shm_inputs(slot), seq, &b) {
                let _ = self.out.try_send(Out::Sound(Msg::AudioShm {
                    seq,
                    slot: slot as u32,
                    len: b.len() as u32,
                    // (0 says nothing: one that has no time left at all says 1.)
                    within_us: within.map_or(0, |w| {
                        u32::try_from(w.as_micros()).unwrap_or(u32::MAX).max(1)
                    }),
                }));
                return;
            }
        }
        let _ = self.out.try_send(Out::Sound(Msg::Audio {
            seq,
            chains: chains.to_vec(),
        }));
    }

    /// A block's results, read and done with, handed back: the reader fills them again
    /// with a later block's, so the desk's clock thread frees nothing.
    /// Never blocks; dropped here only if enough wait already (or without shared memory,
    /// where the reader takes none).
    pub fn recycle(&self, results: Vec<ChainAudio>) {
        if self.shm.get().is_some() {
            let _ = self.spent.try_send(results);
        }
    }

    /// Block `seq`'s results, if they have arrived.
    pub fn take(&self, seq: u64) -> Option<Vec<ChainAudio>> {
        self.results.0.lock_ok().remove(&seq)
    }

    /// Block `seq`'s results, waiting up to `timeout` for them.
    pub fn take_wait(&self, seq: u64, timeout: Duration) -> Option<Vec<ChainAudio>> {
        let end = Instant::now() + timeout;
        let mut res = self.results.0.lock_ok();
        loop {
            if let Some(r) = res.remove(&seq) {
                return Some(r);
            }
            let left = end
                .checked_duration_since(Instant::now())
                .filter(|_| self.alive())?;
            res = self
                .results
                .1
                .wait_timeout(res, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let mut c = self.child.lock_ok();
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// The host program's command, its pipes made.
fn host_command(program: &Helper) -> Command {
    let mut c = program.command();
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    c
}

fn spawn_writer(stdin: ChildStdin, rx: Receiver<Out>, alive: Arc<AtomicBool>) -> io::Result<()> {
    std::thread::Builder::new()
        .name("idn-plugins-tx".into())
        .spawn(move || {
            // Every block's notice goes through here: real-time, as the reader's thread.
            idn_common::rt::audio_this_thread();
            let mut w = BufWriter::new(stdin);
            while let Ok(m) = rx.recv() {
                let written = match &m {
                    Out::Sound(m) => write_msg(&mut w, m),
                    Out::Json(b) => write_json(&mut w, b),
                };
                if written.and_then(|()| w.flush()).is_err() {
                    alive.store(false, Ordering::Relaxed);
                    return;
                }
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod results_tests {
    use super::*;

    /// Only the last few blocks' results are kept: the oldest go, the newest stay.
    #[test]
    fn the_oldest_results_go_first() {
        let mut m: BTreeMap<u64, &str> = BTreeMap::new();
        assert_eq!(trim_oldest(&mut m, 8), None);
        for seq in 0..8 {
            m.insert(seq, "x");
        }
        assert_eq!(trim_oldest(&mut m, 8), None, "eight: none too old");
        m.insert(8, "y");
        assert_eq!(trim_oldest(&mut m, 8), Some("x"));
        assert_eq!(
            m.keys().copied().collect::<Vec<_>>(),
            (1..9).collect::<Vec<_>>()
        );
        // Blocks kept as they come: the last eight.
        let results: Results = Arc::default();
        for seq in 0..20 {
            keep(&results, seq, Vec::new());
        }
        let res = results.0.lock_ok();
        assert_eq!(res.len(), 8);
        assert_eq!(res.keys().next(), Some(&12));
    }
}

#[cfg(test)]
mod folder_tests {
    /// Only paths inside the plugin folders: not relative, not the network, not elsewhere
    #[test]
    fn plugin_paths_outside_the_folders_are_refused() {
        use super::in_plugin_folders;
        assert!(!in_plugin_folders("some.clap"));
        assert!(!in_plugin_folders(r"\\server\share\x.clap"));
        assert!(!in_plugin_folders("//server/share/x.clap"));
        let tmp = std::env::temp_dir();
        assert!(!in_plugin_folders(&tmp.display().to_string()));
    }
}

#[cfg(test)]
mod program_tests {
    use super::*;

    fn args(c: &Command) -> Vec<String> {
        c.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// A host program given by its path runs as it is; a helper set by a host program
    /// gets its arguments before the host's own, and its environment.
    #[test]
    fn the_host_starts_with_the_helpers_arguments() {
        let given = host_program_from(Some("/opt/x/idn-plugin-host".into()));
        assert_eq!(given.program, PathBuf::from("/opt/x/idn-plugin-host"));
        assert!(given.before.is_empty() && given.env.is_empty());
        assert!(args(&host_command(&given)).is_empty());
        assert_eq!(
            args(&scan_command(&given, &["a.clap".into()])),
            ["--scan", "a.clap"]
        );
        let set = Helper {
            program: PathBuf::from("/opt/app/app"),
            before: vec!["--idn-helper".into(), "idn-plugin-host".into()],
            env: vec![("IDN_HELPER_PROGRAM".into(), "/opt/app/app".into())],
        };
        let c = host_command(&set);
        assert_eq!(c.get_program(), "/opt/app/app");
        assert_eq!(args(&c), ["--idn-helper", "idn-plugin-host"]);
        assert!(
            c.get_envs().any(|(k, v)| k == "IDN_HELPER_PROGRAM"
                && v == Some(std::ffi::OsStr::new("/opt/app/app")))
        );
        assert_eq!(
            args(&scan_command(&set, &["a.clap".into()])),
            ["--idn-helper", "idn-plugin-host", "--scan", "a.clap"]
        );
    }
}
