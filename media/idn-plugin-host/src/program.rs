//! The `idn-plugin-host` program ([`main_with`]): CLAP and VST3 plugins in a process of
//! their own, driven by the mixing desk over standard input and output
//! ([`protocol`](crate::protocol)). Each chain
//! has two threads: its main thread, where its plugins are made, told, saved and where
//! their own windows live (with the timers and descriptors those register), and its audio
//! thread, which only processes. A plugin's window can then repaint without making its
//! sound late. The chains of a block run at once on their audio threads (
//! on one thread, ten heavy plugins filled the block).

use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
mod clap;
use idn_common::rt as priority;
mod runloop;
mod scan;
mod vst3;
mod window;

use crate::protocol::{
    ChainAudio, Msg, SHM_BUSY_CHAINS, SHM_BYTES, SHM_ITEM_BYTES, SHM_SLOT_BYTES, SHM_SLOTS,
    busy_mark, parse_chains_into, put_chains, read_msg, shm_busy, shm_get, shm_inputs, shm_put,
    shm_results, write_msg,
};
use runloop::{Fired, RunLoop};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufReader, BufWriter, Write};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use window::{HostWindow, Parent};

/// The desk's rate, as its chains are made at (one desk, one rate).
static RATE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(48_000);

/// A plugin's parameter as the panel shows it.
pub struct Param {
    pub id: u32,
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub value: f64,
    pub text: String,
}

/// A loaded plugin's main-thread side, whatever its format.
pub trait Plugin {
    fn name(&self) -> String;
    /// Samples of latency it adds.
    fn latency(&mut self) -> u32;
    fn params(&mut self) -> Vec<Param>;
    /// Takes effect at the next block.
    fn set_param(&mut self, id: u32, value: f64);
    /// Its state (empty: it keeps none). One it couldn't save is an error, never an empty
    /// one: that took the place of the good one before.
    fn save(&mut self) -> Result<Vec<u8>, String>;
    fn load(&mut self, state: &[u8]) -> Result<(), String>;
    /// Its audio side, taken once, for the chain's audio thread.
    fn processor(&mut self) -> Box<dyn Processor>;
    /// Parameters moved in its own window since last asked: (id, value).
    fn edits(&mut self) -> Vec<(u32, f64)>;
    /// Whether it has an interface of its own that can go in a window here.
    fn has_editor(&mut self) -> bool;
    /// Shows its own interface in `win`; its size.
    fn open_editor(&mut self, win: &HostWindow) -> Result<(u32, u32), String>;
    /// The size its interface wants before a window is made for it (default 640 × 480).
    fn editor_size(&mut self) -> Option<(u32, u32)> {
        None
    }
    fn close_editor(&mut self);
    /// A size its interface asked for since last asked.
    fn take_resize(&mut self) -> Option<(u32, u32)> {
        None
    }
    /// It closed its interface itself.
    fn editor_gone(&mut self) -> bool {
        false
    }
    /// Whether it asked since last asked to be stopped and started: its latency or its
    /// ports are others from then on.
    fn take_restart(&mut self) -> bool {
        false
    }
    /// Stopped and started again, its ports read anew: its new audio side. Called once
    /// the audio side before is dropped.
    fn restart(&mut self) -> Result<Box<dyn Processor>, String> {
        Err("it can't be started again".into())
    }
    /// A timer or descriptor it registered (CLAP).
    fn on_timer(&mut self, _id: u32) {}
    fn on_fd(&mut self, _fd: i32, _flags: u32) {}
}

/// A loaded plugin's audio side: lives on the chain's audio thread.
pub trait Processor: Send {
    /// Processes `io` (planar, `frames` per channel) in place.
    fn process(&mut self, io: &mut [Vec<f32>], frames: usize);
}

/// In a plugin's place while it is stopped: the sound passes as it came.
struct Dry;

impl Processor for Dry {
    fn process(&mut self, _io: &mut [Vec<f32>], _frames: usize) {}
}

/// Parameter changes waiting for a plugin's audio side, from the desk and from the
/// plugin's own window (both formats). The newest value of each parameter only: a
/// bypassed plugin isn't processed, and its queue grew with every change until the
/// bypass ended, then all came in one block.
#[derive(Clone, Default)]
pub struct ToAudio(Arc<Mutex<Vec<(u32, f64)>>>);

impl ToAudio {
    /// `value` for parameter `id` at the next block, in place of one still waiting.
    pub fn set(&self, id: u32, value: f64) {
        let mut q = self.0.lock_ok();
        match q.iter_mut().find(|e| e.0 == id) {
            Some(e) => e.1 = value,
            None => q.push((id, value)),
        }
    }

    /// What waits, onto the end of `pending` (on the audio side: never waits for the
    /// main thread; held there, it is taken at the next block).
    pub fn take_into(&self, pending: &mut Vec<(u32, f64)>) {
        if let Some(mut q) = self.0.try_lock_ok() {
            pending.append(&mut q);
        }
    }
}

/// Buffers of `block` samples for a plugin's ports (VST3: buses) of these `sizes`, by port
/// and channel: the first is the main one, the others (a sidechain) stay silent.
pub fn port_buffers(sizes: &[usize], block: usize) -> Vec<Vec<Vec<f32>>> {
    sizes.iter().map(|&n| vec![vec![0.0; block]; n]).collect()
}

/// The ports after the main one silent again (a plugin may have written in them).
pub fn silence_others(ports: &mut [Vec<Vec<f32>>], frames: usize) {
    for b in ports.iter_mut().skip(1).flatten() {
        b[..frames].fill(0.0);
    }
}

/// The chain's `chans` channels onto a plugin's inputs: a mono chain feeds every input
/// of a stereo plugin. One rule for both formats.
pub fn copy_in(io: &[Vec<f32>], chans: usize, inbuf: &mut [Vec<f32>], frames: usize) {
    for (j, b) in inbuf.iter_mut().enumerate() {
        b[..frames].copy_from_slice(&io[j % chans][..frames]);
    }
}

/// A plugin's outputs onto the chain's `chans` channels: a mono plugin's on every one.
pub fn copy_out(outbuf: &[Vec<f32>], io: &mut [Vec<f32>], chans: usize, frames: usize) {
    for (c, o) in io.iter_mut().enumerate().take(chans) {
        o[..frames].copy_from_slice(&outbuf[c % outbuf.len()][..frames]);
    }
}

/// What a chain's main thread gets when a plugin is made: its run loop and its number.
pub struct Ui {
    pub runloop: Rc<RunLoop>,
    pub owner: u64,
}

/// Opens a plugin by its key (`clap:PATH#ID`, `vst3:PATH#CLASS`) for `channels` channels.
fn open(
    key: &str,
    channels: usize,
    rate: f64,
    block: usize,
    ui: Ui,
) -> Result<Box<dyn Plugin>, String> {
    let (format, rest) = key
        .split_once(':')
        .ok_or("a plugin key is FORMAT:PATH#ID")?;
    let (path, id) = rest
        .rsplit_once('#')
        .ok_or("a plugin key is FORMAT:PATH#ID")?;
    match format {
        "clap" => clap::open(path, id, channels, rate, block, ui),
        "vst3" => vst3::open(path, id, channels, rate, block, ui),
        f => Err(format!("unknown plugin format {f:?}")),
    }
}

/// Plugin `p` of a `chain` command (`{"key", "state"}`), with its saved state in it.
fn load_one(
    p: &Value,
    channels: usize,
    rate: f64,
    block: usize,
    ui: Ui,
) -> Result<Box<dyn Plugin>, String> {
    let key = p["key"].as_str().ok_or("plugins: each with a key")?;
    let mut plugin = open(key, channels, rate, block, ui).map_err(|e| format!("{key}: {e}"))?;
    if let Some(s) = p["state"].as_str().filter(|s| !s.is_empty()) {
        let bytes = idn_common::text::unbase64_r(s).map_err(|e| format!("{key}: state: {e}"))?;
        plugin
            .load(&bytes)
            .map_err(|e| format!("{key}: state: {e}"))?;
    }
    Ok(plugin)
}

/// A chain's plugins on its main thread.
struct Chain {
    plugins: Vec<Slot>,
}

struct Slot {
    plugin: Box<dyn Plugin>,
    owner: u64,
    bypass: bool,
    window: Option<HostWindow>,
    restart: Restart,
}

/// A plugin's restart it asked for ([`Plugin::take_restart`]).
#[derive(Default)]
struct Restart {
    asked: bool,
    last: Option<Instant>,
    /// Its audio side being let go by the audio thread, told here once it is.
    stopping: Option<Receiver<()>>,
    /// Why it couldn't be started again, while its chain plays without it.
    failed: Option<String>,
    /// When it is tried again by itself while it can't be, and the waits after.
    again: Option<(Backoff, Instant)>,
}

/// The first and the longest wait before a plugin that couldn't be started again is tried
/// again by itself.
const TRY_AGAIN: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(60));

/// A plugin is stopped and started at most this often (one that asks each time it is
/// started would never play).
const RESTART_EVERY: Duration = Duration::from_secs(1);

impl Chain {
    /// Samples of latency the chain adds (bypassed plugins add none, nor do those that
    /// couldn't be started again).
    fn latency(&mut self) -> u32 {
        self.plugins
            .iter_mut()
            .filter(|p| !p.bypass && p.restart.failed.is_none())
            .map(|p| p.plugin.latency())
            // (Saturating: two plugins' latencies past u32 panicked a debug build and
            // wrapped a release one; the desk takes at most a second.)
            .fold(0u32, u32::saturating_add)
    }
}

/// Each plugin's output peak (a level, not dB) since it was last read, by its place in
/// the chain: written by the chain's audio thread, read (and cleared) by its main thread
/// for the panel's per-slot meters.
type Levels = Arc<Mutex<Vec<f32>>>;

/// Where one of a chain's threads notes the plugin it is in, in the desk's shared memory
/// (`protocol::shm_busy`): the desk reads it when the host crashes, to tell which plugin
/// did it.
struct Note {
    region: Arc<idn_common::shm::Region>,
    at: usize,
    /// Its place's token: the place is free again once no thread holds one.
    _lane: Arc<()>,
}

impl Note {
    /// The note's u64.
    fn cell(&self) -> Option<&AtomicU64> {
        self.region.atomic_u64(self.at)
    }
}

/// Writes `mark` (`busy_mark`; 0: in no plugin) in a thread's note, if it has one: one
/// store, nothing locked or allocated (the audio thread does it for each plugin).
fn mark_busy(cell: Option<&AtomicU64>, mark: u64) {
    if let Some(c) = cell {
        c.store(mark, Ordering::Release);
    }
}

/// Work for a chain's audio thread.
enum AudioJob {
    /// Block `seq` of its sound, its result to the thread that gathers them.
    Block(u64, ChainAudio),
    /// New processors (old ones dropped there first), with the chain's channels.
    Install(usize, Vec<(Box<dyn Processor>, bool)>, Sender<()>),
    Bypass(usize, bool),
    /// Plugin `.0`'s processor dropped there ([`Dry`] in its place), then told.
    Take(usize, Sender<()>),
    /// Plugin `.0`'s new processor.
    Put(usize, Box<dyn Processor>),
}

/// Starts a chain's audio thread; it notes the plugin it processes in `note`.
fn audio_worker(
    id: u32,
    done: Sender<(u64, ChainAudio)>,
    levels: Levels,
    note: Option<Note>,
) -> Sender<AudioJob> {
    let (tx, rx): (Sender<AudioJob>, Receiver<AudioJob>) = channel();
    std::thread::Builder::new()
        .name(format!("chain {id} audio"))
        .spawn(move || {
            priority::audio_this_thread();
            priority::flush_denormals();
            let cell = note.as_ref().and_then(Note::cell);
            let mut channels = 0usize;
            let mut procs: Vec<(Box<dyn Processor>, bool)> = Vec::new();
            let mut buf: Vec<Vec<f32>> = Vec::new();
            while let Ok(job) = rx.recv() {
                match job {
                    AudioJob::Install(ch, p, ack) => {
                        // (The old processors are dropped here: their plugins' code runs.)
                        mark_busy(cell, busy_mark(id, None, false));
                        procs = p;
                        mark_busy(cell, 0);
                        channels = ch;
                        buf = vec![Vec::new(); ch];
                        *levels.lock_ok() = vec![0.0; procs.len()];
                        let _ = ack.send(());
                    }
                    AudioJob::Bypass(i, on) => {
                        if let Some(p) = procs.get_mut(i) {
                            p.1 = on;
                        }
                    }
                    AudioJob::Take(i, ack) => {
                        if let Some(p) = procs.get_mut(i) {
                            mark_busy(cell, busy_mark(id, Some(i), false));
                            p.0 = Box::new(Dry);
                            mark_busy(cell, 0);
                        }
                        let _ = ack.send(());
                    }
                    AudioJob::Put(i, new) => {
                        if let Some(p) = procs.get_mut(i) {
                            p.0 = new;
                        }
                    }
                    AudioJob::Block(seq, b) => {
                        let out = if procs.is_empty() {
                            b
                        } else {
                            process(channels, &mut procs, &mut buf, b, &levels, cell)
                        };
                        let _ = done.send((seq, out));
                    }
                }
            }
        })
        .expect("a thread for a chain");
    tx
}

/// A block through its chain, each plugin noted in `cell` while it runs.
fn process(
    channels: usize,
    procs: &mut [(Box<dyn Processor>, bool)],
    buf: &mut [Vec<f32>],
    b: ChainAudio,
    levels: &Levels,
    cell: Option<&AtomicU64>,
) -> ChainAudio {
    let frames = b.frames as usize;
    let chain = b.chain;
    // The block into the chain's buffers (missing channels silent).
    for (ch, x) in buf.iter_mut().enumerate() {
        x.clear();
        if ch < b.channels as usize {
            x.extend_from_slice(b.channel(ch));
        } else {
            x.resize(frames, 0.0);
        }
    }
    // Each plugin's output peak, kept until read (never waiting for the reader: a busy
    // lock skips this block's). Taken after each plugin, never held while one runs: a
    // plugin hung in its processing held it, and the chain's main thread waited for it
    // for good at the next "levels".
    for (i, (p, bypass)) in procs.iter_mut().enumerate() {
        if !*bypass {
            mark_busy(cell, busy_mark(chain, Some(i), false));
            p.process(buf, frames);
        }
        if let Some(mut held) = levels.try_lock_ok()
            && let Some(l) = held.get_mut(i)
        {
            let peak = buf
                .iter()
                .flat_map(|x| x[..frames].iter())
                .fold(0f32, |m, v| m.max(v.abs()));
            *l = l.max(peak);
        }
    }
    mark_busy(cell, 0);
    // Into the block's own buffer (no allocation per block when the channels match).
    let mut data = b.data;
    data.clear();
    for x in buf.iter() {
        data.extend_from_slice(&x[..frames]);
    }
    ChainAudio {
        chain: b.chain,
        channels: channels as u16,
        frames: b.frames,
        data,
    }
}

/// Work for a chain's main thread: a command, answered on the sender.
/// A chain's command and its request's id: the chain's thread answers it itself.
type Job = (Value, Value);

/// Starts a chain's main thread; it ends (closing windows, dropping its plugins there,
/// after their audio sides) when its sender is dropped. It notes the plugin it calls in
/// `note`.
fn main_worker(
    id: u32,
    audio: Sender<AudioJob>,
    events: Sender<Msg>,
    levels: Levels,
    note: Option<Note>,
) -> Sender<Job> {
    let (tx, rx): (Sender<Job>, Receiver<Job>) = channel();
    std::thread::Builder::new()
        .name(format!("chain {id}"))
        .spawn(move || {
            // Below the audio threads. (On any CPU until its first window: a thread a plugin
            // starts as it is made has this one's CPUs, and a plugin's own sound threads were
            // all kept on one, the one its window draws on.)
            priority::background_this_thread();
            let mut drew = false;
            let cell = note.as_ref().and_then(Note::cell);
            let rl = Rc::new(RunLoop::default());
            let mut chain: Option<Chain> = None;
            let mut next_owner = 1u64;
            loop {
                let busy = rl.busy()
                    || chain
                        .as_ref()
                        .is_some_and(|c| c.plugins.iter().any(|p| p.window.is_some()));
                // With a window open: the run loop's timers, descriptors and window events
                // every few milliseconds between commands.
                let job = if busy {
                    match rx.recv_timeout(Duration::from_millis(5)) {
                        Ok(j) => Some(j),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match rx.recv() {
                        Ok(j) => Some(j),
                        Err(_) => break,
                    }
                };
                if let Some((v, request)) = job {
                    let plugin = v["index"].as_u64().map(|i| i as usize);
                    // Plugins' windows draw here: on one CPU from the first one on, so a busy
                    // interface never keeps the audio threads waiting for theirs.
                    if !drew && v["cmd"].as_str() == Some("editor") {
                        drew = true;
                        priority::lower_this_thread();
                    }
                    mark_busy(cell, busy_mark(id, plugin, true));
                    let mut r = match command(
                        &v,
                        &mut chain,
                        &rl,
                        &mut next_owner,
                        &audio,
                        id,
                        &levels,
                        cell,
                    ) {
                        Ok(r) => r,
                        Err(e) => json!({"error": e}),
                    };
                    mark_busy(cell, 0);
                    r["id"] = request;
                    let _ = events.send(Msg::Json(r));
                }
                if let Some(c) = chain.as_mut() {
                    service(id, c, &rl, &events, cell);
                    restarts(id, c, &audio, &events, cell);
                }
            }
            // The audio side goes first, then the plugins (CLAP deactivates with it back).
            // An audio thread stuck in a plugin still holds their processors: they are
            // kept for good then, never unloaded under a running call.
            mark_busy(cell, busy_mark(id, None, true));
            let (ack, done) = channel();
            let freed = audio.send(AudioJob::Install(0, Vec::new(), ack)).is_err()
                || done.recv_timeout(Duration::from_secs(2)).is_ok();
            if freed {
                drop(chain);
            } else {
                std::mem::forget(chain);
            }
            mark_busy(cell, 0);
        })
        .expect("a thread for a chain");
    tx
}

/// Timers, descriptors, windows closed or resized, and parameters moved in windows; the
/// plugin called noted in `cell` (the chain's main thread's note).
fn service(id: u32, c: &mut Chain, rl: &RunLoop, events: &Sender<Msg>, cell: Option<&AtomicU64>) {
    for f in rl.due() {
        match f {
            Fired::Func(f) => {
                mark_busy(cell, busy_mark(id, None, true));
                f();
            }
            Fired::Timer(owner, t) => {
                if let Some((i, s)) = c
                    .plugins
                    .iter_mut()
                    .enumerate()
                    .find(|(_, s)| s.owner == owner)
                {
                    mark_busy(cell, busy_mark(id, Some(i), true));
                    s.plugin.on_timer(t);
                }
            }
            Fired::Fd(owner, fd, flags) => {
                if let Some((i, s)) = c
                    .plugins
                    .iter_mut()
                    .enumerate()
                    .find(|(_, s)| s.owner == owner)
                {
                    mark_busy(cell, busy_mark(id, Some(i), true));
                    s.plugin.on_fd(fd, flags);
                }
            }
        }
    }
    mark_busy(cell, busy_mark(id, None, true));
    window::pump();
    for (i, s) in c.plugins.iter_mut().enumerate() {
        mark_busy(cell, busy_mark(id, Some(i), true));
        if let Some(w) = s.window.as_mut() {
            if w.closed() || s.plugin.editor_gone() {
                s.plugin.close_editor();
                s.window = None;
                let _ = events.send(Msg::Json(
                    json!({"event": "editor_closed", "chain": id, "index": i}),
                ));
            } else if let Some((width, height)) = s.plugin.take_resize() {
                w.resize(width, height);
            }
        }
        for (param, value) in s.plugin.edits() {
            let _ = events.send(Msg::Json(
                json!({"event": "param", "chain": id, "index": i, "param": param, "value": value}),
            ));
        }
    }
    mark_busy(cell, 0);
}

/// The plugins that asked for it stopped and started, their chain playing on without them
/// meanwhile; the desk reads the chain's latency again by itself. (Not acted on, a plugin
/// whose look-ahead was changed kept the old one, or its sound was out of line.) One that
/// couldn't be started again is told to the desk by its place, tried again by itself
/// ([`TRY_AGAIN`]; its place in the chain passes the sound meanwhile), and told again once a
/// later restart of it works.
fn restarts(
    id: u32,
    c: &mut Chain,
    audio: &Sender<AudioJob>,
    events: &Sender<Msg>,
    cell: Option<&AtomicU64>,
) {
    for (i, s) in c.plugins.iter_mut().enumerate() {
        let r = &mut s.restart;
        r.asked |= s.plugin.take_restart();
        let now = Instant::now();
        r.asked |= r.stopping.is_none() && r.again.as_ref().is_some_and(|(_, at)| now >= *at);
        if r.stopping.is_none() && r.asked && r.last.is_none_or(|t| t.elapsed() >= RESTART_EVERY) {
            let (ack, stopping) = channel();
            if audio.send(AudioJob::Take(i, ack)).is_ok() {
                (r.asked, r.last, r.stopping) = (false, Some(Instant::now()), Some(stopping));
            }
        }
        let Some(stopping) = &r.stopping else {
            continue;
        };
        match stopping.recv_timeout(Duration::from_millis(100)) {
            Ok(()) => r.stopping = None,
            // (The audio thread is busy in a plugin: looked at again next time.)
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                r.stopping = None;
                continue;
            }
        }
        mark_busy(cell, busy_mark(id, Some(i), true));
        match s.plugin.restart() {
            Ok(p) => {
                let _ = audio.send(AudioJob::Put(i, p));
                s.restart.again = None;
                if s.restart.failed.take().is_some() {
                    let _ = events.send(Msg::Json(
                        json!({"event": "plugin_running", "chain": id, "index": i}),
                    ));
                }
            }
            // (Not "failed": the chain goes on, and the desk would set it aside.)
            Err(e) => {
                let e = format!(
                    "{} couldn't be started again ({e}): this strip plays without it",
                    s.plugin.name()
                );
                // (Said once while it goes on failing for the same reason.)
                if s.restart.failed.as_ref() != Some(&e) {
                    eprintln!("idn-plugin-host: chain {id}: {e}");
                    let _ = events.send(Msg::Json(
                        json!({"event": "plugin_failed", "chain": id, "index": i, "error": e}),
                    ));
                }
                s.restart.failed = Some(e);
                let mut waits = match s.restart.again.take() {
                    Some((waits, _)) => waits,
                    None => Backoff::new(TRY_AGAIN.0, TRY_AGAIN.1),
                };
                let at = Instant::now() + waits.next();
                s.restart.again = Some((waits, at));
            }
        }
        mark_busy(cell, 0);
    }
}

/// How long a block may take before its slow chains are left out of the answer: the desk
/// has long since gone on without them (it takes block k − 1's results with block k).
/// A chain that misses it is stuck: sent nothing until its late result comes, so that one
/// plugin hung in its processing doesn't hold up every block (a
/// 1 s limit made every block take 1 s and every insert on the desk play dry).
const BLOCK_LIMIT: Duration = Duration::from_millis(50);
/// The most a `patient` desk may have a block's plugins waited for.
const PATIENT_MOST: Duration = Duration::from_secs(600);

/// The pipe to the desk, taken off standard output before any plugin loads: plugins print
/// (version banners, debug lines), and their bytes in the stream made the desk see a
/// broken host and start it again every 5 s. Their standard output is standard error from
/// here on.
fn protocol_out() -> std::fs::File {
    #[cfg(unix)]
    // SAFETY: plain descriptor calls on 1 and 2 before any other thread runs; the
    // duplicate is owned by the File alone. (Should dup2 fail, plugins' output still
    // goes into the stream, as before.)
    unsafe {
        use std::os::fd::FromRawFd;
        let fd = libc::dup(1);
        assert!(fd >= 0, "no standard output");
        libc::dup2(2, 1);
        std::fs::File::from_raw_fd(fd)
    }
    #[cfg(windows)]
    // SAFETY: the standard handles are this process's; the duplicate is owned by the File
    // alone. The C runtime's descriptor 1 goes to standard error too (closing the original
    // handle; the duplicate stays).
    unsafe {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        unsafe extern "C" {
            fn _dup2(from: i32, to: i32) -> i32;
        }
        let (me, out) = (GetCurrentProcess(), GetStdHandle(STD_OUTPUT_HANDLE));
        let mut ours = std::ptr::null_mut();
        if DuplicateHandle(me, out, me, &mut ours, 0, 0, DUPLICATE_SAME_ACCESS) == 0 {
            ours = out;
        } else {
            SetStdHandle(STD_OUTPUT_HANDLE, GetStdHandle(STD_ERROR_HANDLE));
            _dup2(2, 1);
        }
        std::fs::File::from_raw_handle(ours as _)
    }
}

/// The plugin host's whole program, `args` without the program's name: the plugin host
/// [`main`] runs, for a host program that carries it in its own executable. Run it in a
/// process of its own, started for it (`--scan [PATH]...` lists the plugins; with no
/// arguments it serves the desk on standard input and output until that input closes).
/// It takes the process's standard output for itself, and a plugin that crashes takes
/// that process down, not the desk. Never call it inside a desk's process.
pub fn main_with(args: impl IntoIterator<Item = String>) -> ExitCode {
    // A scan, in a process of its own.
    let args: Vec<String> = args.into_iter().collect();
    // (The pipe taken first in a scan too: plugins' own printing went into its lines, and
    // a plugin was lost or reported as crashed.)
    let pipe = protocol_out();
    if args.first().is_some_and(|a| a == "--scan") {
        scan::run(&args[1..], pipe);
        return ExitCode::SUCCESS;
    }
    // This thread hands the blocks out and gathers them: as urgent as the audio threads.
    priority::audio_this_thread();
    let mut input = BufReader::new(std::io::stdin().lock());
    // Answers, results and events all go out through one writer.
    let (out_tx, out_rx) = channel::<Msg>();
    std::thread::spawn(move || {
        priority::audio_this_thread();
        let mut out = BufWriter::new(pipe);
        while let Ok(m) = out_rx.recv() {
            if write_msg(&mut out, &m).and_then(|()| out.flush()).is_err() {
                std::process::exit(0);
            }
        }
    });
    let (done_tx, done_rx) = channel::<(u64, ChainAudio)>();
    let mut workers: BTreeMap<u32, (Sender<Job>, Sender<AudioJob>)> = BTreeMap::new();
    // The desk's shared memory for the audio, once it offers one (`shm`).
    let mut shm: Option<Arc<idn_common::shm::Region>> = None;
    // Each place for notes in it (`Note`), free once no chain's thread holds its token: a
    // removed chain's threads keep it until they end (it went to the next
    // chain at once, and the old threads' last notes wrote over the new one's).
    let lanes: Vec<Arc<()>> = (0..SHM_BUSY_CHAINS).map(|_| Arc::new(())).collect();
    // Chains that missed a block's limit, with that block: sent nothing until it's back.
    let mut stuck: BTreeMap<u32, u64> = BTreeMap::new();
    let mut shm_buf: Vec<u8> = Vec::new();
    // The last block's results once written, their buffers filled again by the next.
    let mut spare: Vec<ChainAudio> = Vec::new();
    // How long a block's plugins are waited for while the desk has no clock to keep
    // (`patient`).
    let mut patient: Option<Duration> = None;
    while let Ok(m) = read_msg(&mut input) {
        let reply = match m {
            Msg::Json(v) => {
                let id = v["id"].clone();
                let cmd = v["cmd"].as_str().unwrap_or("").to_owned();
                let mut r = match v["chain"].as_u64().map(|n| n as u32) {
                    // A chain's command: on its main thread (a new chain gets its threads).
                    Some(n) => {
                        if cmd == "chain" && !workers.contains_key(&n) {
                            let levels = Levels::default();
                            // Its place for notes, if one is free (and shared memory is in
                            // use): else a crash in it isn't tied to a plugin.
                            let lane = lanes.iter().position(|t| Arc::strong_count(t) == 1);
                            let note_for = |main: bool| {
                                shm.clone().zip(lane).map(|(region, l)| Note {
                                    region,
                                    at: shm_busy(l, main),
                                    _lane: lanes[l].clone(),
                                })
                            };
                            let audio =
                                audio_worker(n, done_tx.clone(), levels.clone(), note_for(false));
                            let main = main_worker(
                                n,
                                audio.clone(),
                                out_tx.clone(),
                                levels,
                                note_for(true),
                            );
                            workers.insert(n, (main, audio));
                            stuck.remove(&n);
                            forget_told(n);
                        }
                        match workers.get(&n) {
                            None => json!({"error": "no such chain"}),
                            Some((w, _)) => {
                                // Answered by the chain's thread when it is done: waiting
                                // here held up every chain's audio while one built a plugin
                                // or painted its editor (up to 30 s dry).
                                let sent = w.send((v, id.clone())).is_ok();
                                if cmd == "remove" {
                                    workers.remove(&n);
                                    stuck.remove(&n);
                                    forget_told(n);
                                }
                                if sent {
                                    continue;
                                }
                                json!({"error": "the chain's thread stopped"})
                            }
                        }
                    }
                    _ => match cmd.as_str() {
                        // The audio through the desk's shared memory (protocol.rs).
                        "shm" => {
                            let fits = v["slots"].as_u64() == Some(SHM_SLOTS as u64)
                                && v["slot_bytes"].as_u64() == Some(SHM_SLOT_BYTES as u64)
                                && v["busy_chains"].as_u64() == Some(SHM_BUSY_CHAINS as u64);
                            match idn_common::shm::Region::open(
                                v["name"].as_str().unwrap_or(""),
                                SHM_BYTES,
                            ) {
                                Ok(r) if fits => {
                                    shm = Some(Arc::new(r));
                                    json!({"ok": true})
                                }
                                Ok(_) => json!({"error": "another layout of shared memory"}),
                                Err(e) => json!({"error": format!("shared memory: {e}")}),
                            }
                        }
                        // (In the pipe's order: from the next block on.)
                        "patient" => {
                            let ms = v["wait_ms"].as_u64().unwrap_or(0);
                            let wait = Duration::from_millis(ms).min(PATIENT_MOST);
                            patient = (!wait.is_zero()).then_some(wait);
                            json!({"ok": true})
                        }
                        other => json!({"error": format!("no command {other:?}")}),
                    },
                };
                r["id"] = id;
                Msg::Json(r)
            }
            Msg::Audio {
                seq,
                chains: blocks,
            } => Msg::Audio {
                seq,
                chains: run_block(
                    seq, blocks, &workers, &done_rx, &mut stuck, &out_tx, patient, None,
                ),
            },
            // In the shared memory: read, run, the results written back to the slot (on
            // the pipe if they don't fit). A slot whose stamp isn't this block's (the desk
            // came round to it again while this one waited) is answered with nothing: the
            // desk plays those chains dry.
            Msg::AudioShm {
                seq,
                slot,
                len,
                within_us,
            } => {
                let within = (within_us > 0).then(|| Duration::from_micros(within_us.into()));
                let slot = slot as usize;
                // (At most a slot, before anything is allocated; the buffer kept between
                // blocks.)
                let b = &mut shm_buf;
                b.clear();
                b.resize((len as usize).min(SHM_ITEM_BYTES + 1), 0);
                let mut blocks = std::mem::take(&mut spare);
                let whole = shm.as_ref().is_some_and(|r| {
                    slot < SHM_SLOTS
                        && b.len() <= SHM_ITEM_BYTES
                        && shm_get(r, shm_inputs(slot), seq, b)
                        && parse_chains_into(b, &mut blocks).is_ok_and(|s| s == seq)
                });
                if !whole {
                    // (An earlier block's sound, or half of this one.)
                    blocks.clear();
                }
                let done = run_block(
                    seq, blocks, &workers, &done_rx, &mut stuck, &out_tx, patient, within,
                );
                b.clear();
                put_chains(b, seq, &done);
                match &shm {
                    Some(r) if shm_put(r, shm_results(slot), seq, b) => {
                        spare = done;
                        Msg::AudioShm {
                            seq,
                            slot: slot as u32,
                            len: b.len() as u32,
                            within_us: 0,
                        }
                    }
                    _ => Msg::Audio { seq, chains: done },
                }
            }
        };
        if out_tx.send(reply).is_err() {
            break;
        }
    }
    ExitCode::SUCCESS
}

/// [`main_with`] with this process's own arguments: the `idn-plugin-host` program's
/// `main`. Only in a process of its own, as for [`main_with`].
pub fn main() -> ExitCode {
    main_with(std::env::args().skip(1))
}

// What the desk was told of each chain: "stuck" at most once a second, "running" only
// after a "stuck" (one just too slow for the block said both every block).
thread_local! {
    static TOLD: std::cell::RefCell<BTreeMap<u32, Instant>> = Default::default();
}
// (Told "stuck" since it last ran: the desk is to hear it runs again.)
thread_local! {
    static SAID_STUCK: std::cell::RefCell<std::collections::BTreeSet<u32>> = Default::default();
}

/// Chain `chain` removed, or made again under its number: what the desk was told of it
/// forgotten, so the next chain of that number that hangs is told "stuck" (it was never
/// told while the old one's "stuck" was remembered).
fn forget_told(chain: u32) {
    TOLD.with(|t| t.borrow_mut().remove(&chain));
    SAID_STUCK.with(|s| s.borrow_mut().remove(&chain));
}

/// Every chain's block to its audio thread at once, then the results gathered (within
/// [`BLOCK_LIMIT`]; a chain late past it is left out, and plays dry). Chains in `stuck`
/// get nothing until their late result arrives; both changes are told to the desk
/// (`{"event": "stuck"|"running", "chain"}`). `patient`: no clock is kept, and every chain
/// is waited for up to that long, one still at an earlier block first. `within`: how long
/// the desk said it waits for this block.
#[allow(clippy::too_many_arguments)]
fn run_block(
    seq: u64,
    blocks: Vec<ChainAudio>,
    workers: &BTreeMap<u32, (Sender<Job>, Sender<AudioJob>)>,
    done_rx: &std::sync::mpsc::Receiver<(u64, ChainAudio)>,
    stuck: &mut BTreeMap<u32, u64>,
    events: &Sender<Msg>,
    patient: Option<Duration>,
    within: Option<Duration>,
) -> Vec<ChainAudio> {
    let tell_stuck = |chain: u32| {
        TOLD.with(|t| {
            let mut t = t.borrow_mut();
            let due = t
                .get(&chain)
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
            if due {
                t.insert(chain, Instant::now());
            }
            due
        })
    };
    let back = |chain: u32, stuck: &mut BTreeMap<u32, u64>| {
        if stuck.remove(&chain).is_some() && SAID_STUCK.with(|s| s.borrow_mut().remove(&chain)) {
            eprintln!("idn-plugin-host: chain {chain} answers again");
            let _ = events.send(Msg::Json(json!({"event": "running", "chain": chain})));
        }
    };
    // Late results since the last block: their chains run again.
    while let Ok((_, c)) = done_rx.try_recv() {
        back(c.chain, stuck);
    }
    // The answer goes while the desk still waits for it (as it said; else a block's time, and
    // a little more): a chain
    // not done by then is left out of this block alone (dry on its own strip), not every
    // chain held up to the 50 ms limit and the whole desk dry.
    let frames = blocks.iter().map(|b| b.frames).max().unwrap_or(0);
    // In the desk's own rate (in 48 kHz frames, at 96 kHz it waited past the
    // desk's own wait and the whole desk played dry).
    let rate = f64::from(RATE.load(std::sync::atomic::Ordering::Relaxed).max(8_000));
    let mut deadline = BLOCK_LIMIT.min(within.unwrap_or_else(|| {
        Duration::from_secs_f64(f64::from(frames) / rate) + Duration::from_micros(500)
    }));
    if let Some(wait) = patient {
        let end = Instant::now() + wait;
        while blocks.iter().any(|b| stuck.contains_key(&b.chain)) {
            let left = end.saturating_duration_since(Instant::now());
            match done_rx.recv_timeout(left) {
                Ok((_, c)) => back(c.chain, stuck),
                Err(_) => break,
            }
        }
        deadline = end.saturating_duration_since(Instant::now());
    }
    let mut waiting = Vec::new();
    for b in blocks {
        let chain = b.chain;
        if stuck.contains_key(&chain) {
            continue;
        }
        let Some((_, a)) = workers.get(&chain) else {
            continue;
        };
        if a.send(AudioJob::Block(seq, b)).is_ok() {
            waiting.push(chain);
            continue;
        }
        // Its audio thread ended (a plugin panicked in it): left out from now on, and
        // the desk told once, as for a chain that stopped answering (left
        // out of every block with no word, the panel showing it running).
        stuck.insert(chain, seq);
        if SAID_STUCK.with(|s| s.borrow_mut().insert(chain)) {
            eprintln!("idn-plugin-host: chain {chain}'s audio thread ended: left out");
            let _ = events.send(Msg::Json(json!({
                "event": "failed",
                "chain": chain,
                "error": "a plugin crashed this strip's audio: it plays without its plugins",
            })));
        }
    }
    let mut done = Vec::with_capacity(waiting.len());
    let end = Instant::now() + deadline;
    while done.len() < waiting.len() {
        let Some(left) = end.checked_duration_since(Instant::now()) else {
            break;
        };
        match done_rx.recv_timeout(left) {
            Ok((s, c)) if s == seq => done.push(c),
            // (A result for an earlier block, late past the limit: dropped.)
            Ok((_, c)) => back(c.chain, stuck),
            Err(_) => break,
        }
    }
    for chain in waiting {
        if !done.iter().any(|c| c.chain == chain) {
            stuck.insert(chain, seq);
        }
    }
    // Every chain left out and not told of yet: told now, or once the last "stuck" told
    // of it is a second old (only a chain just left out was looked at: one that answered
    // and hung again within the second was left out for good with no word).
    for (&chain, &since) in stuck.iter() {
        if !SAID_STUCK.with(|s| s.borrow().contains(&chain)) && tell_stuck(chain) {
            SAID_STUCK.with(|s| s.borrow_mut().insert(chain));
            eprintln!(
                "idn-plugin-host: chain {chain} missed block {since}: left out until it answers"
            );
            let _ = events.send(Msg::Json(json!({"event": "stuck", "chain": chain})));
        }
    }
    done.sort_by_key(|c| c.chain);
    done
}

/// A chain's command on its main thread (`cell`: its note, for the plugin being made).
#[allow(clippy::too_many_arguments)]
fn command(
    v: &Value,
    chain: &mut Option<Chain>,
    rl: &Rc<RunLoop>,
    next_owner: &mut u64,
    audio: &Sender<AudioJob>,
    id: u32,
    levels: &Levels,
    cell: Option<&AtomicU64>,
) -> Result<Value, String> {
    let index = || {
        v["index"]
            .as_u64()
            .map(|i| i as usize)
            .ok_or("index: a number")
    };
    fn slot(chain: &mut Option<Chain>, i: usize) -> Result<&mut Slot, String> {
        let c = chain.as_mut().ok_or("no such chain")?;
        c.plugins
            .get_mut(i)
            .ok_or_else(|| "no such plugin".to_owned())
    }
    let latency = |chain: &mut Option<Chain>| chain.as_mut().map_or(0, Chain::latency);
    match v["cmd"].as_str().unwrap_or("") {
        "chain" => {
            let channels = v["channels"].as_u64().unwrap_or(2).clamp(1, 8) as usize;
            let rate = v["rate"].as_f64().unwrap_or(48_000.0);
            if (8_000.0..=384_000.0).contains(&rate) {
                RATE.store(rate as u32, std::sync::atomic::Ordering::Relaxed);
            }
            let block = v["block"].as_u64().unwrap_or(96).clamp(1, 8192) as usize;
            let mut plugins = Vec::new();
            for (i, p) in v["plugins"].as_array().into_iter().flatten().enumerate() {
                mark_busy(cell, busy_mark(id, Some(i), true));
                let owner = *next_owner;
                *next_owner += 1;
                let ui = Ui {
                    runloop: rl.clone(),
                    owner,
                };
                match load_one(p, channels, rate, block, ui) {
                    Ok(plugin) => plugins.push(Slot {
                        plugin,
                        owner,
                        bypass: p["bypass"].as_bool().unwrap_or(false),
                        window: None,
                        restart: Restart::default(),
                    }),
                    // (With its place: the desk says which of the strip's plugins it was.)
                    Err(e) => return Ok(json!({"error": e, "index": i})),
                }
            }
            mark_busy(cell, busy_mark(id, None, true));
            let procs: Vec<(Box<dyn Processor>, bool)> = plugins
                .iter_mut()
                .map(|s| (s.plugin.processor(), s.bypass))
                .collect();
            // The new audio side in place (the old one dropped there), then the old plugins.
            let (ack, done) = channel();
            audio
                .send(AudioJob::Install(channels, procs, ack))
                .map_err(|_| "the chain's audio thread stopped")?;
            if done.recv_timeout(Duration::from_secs(5)).is_err() {
                // The audio thread is stuck in a plugin and takes the new processors when
                // it frees itself: their plugins must outlive them, so they are kept for
                // good rather than dropped here under a running processor. Rare, and
                // the desk builds the chain again.
                std::mem::forget(plugins);
                return Err("the chain's audio thread didn't answer".into());
            }
            let mut c = Chain { plugins };
            let latency = c.latency();
            let described: Vec<Value> = c
                .plugins
                .iter_mut()
                .map(|p| json!({"name": p.plugin.name(), "params": params_json(p.plugin.params())}))
                .collect();
            drop_chain(chain, rl);
            *chain = Some(c);
            let _ = id;
            Ok(json!({"latency": latency, "plugins": described}))
        }
        "remove" => {
            let (ack, done) = channel();
            let freed = audio.send(AudioJob::Install(0, Vec::new(), ack)).is_err()
                || done.recv_timeout(Duration::from_secs(5)).is_ok();
            if !freed {
                // Stuck in a plugin: the plugins outlive their processors, kept for good
                // (as for "chain").
                if let Some(c) = chain.take() {
                    for s in &c.plugins {
                        rl.remove_owner(s.owner);
                    }
                    std::mem::forget(c);
                }
                return Err("the chain's audio thread didn't answer".into());
            }
            drop_chain(chain, rl);
            Ok(json!({}))
        }
        // A chain's latency now: many plugins know it only once they run (
        // LSP's limiters said 0 when built, then delayed by their look-ahead).
        "latency" => Ok(json!({"latency": latency(chain)})),
        // Each plugin's output peak since the last time (cleared now), in dBFS.
        "levels" => {
            let mut l = levels.lock_ok();
            let db: Vec<f64> = l
                .iter()
                .map(|&v| {
                    if v > 1e-7 {
                        (20.0 * f64::from(v).log10() * 10.0).round() / 10.0
                    } else {
                        -144.0
                    }
                })
                .collect();
            l.iter_mut().for_each(|v| *v = 0.0);
            Ok(json!({ "levels": db }))
        }
        "params" => {
            let p = &mut slot(chain, index()?)?.plugin;
            Ok(json!({"name": p.name(), "params": params_json(p.params()), "latency": p.latency()}))
        }
        "set" => {
            let i = index()?;
            let p = &mut slot(chain, i)?.plugin;
            let id = v["param"].as_u64().ok_or("param: a parameter id")? as u32;
            p.set_param(id, v["value"].as_f64().ok_or("value: a number")?);
            Ok(json!({"latency": latency(chain)}))
        }
        "bypass" => {
            let i = index()?;
            let on = v["on"].as_bool().ok_or("on: true or false")?;
            slot(chain, i)?.bypass = on;
            let _ = audio.send(AudioJob::Bypass(i, on));
            Ok(json!({"latency": latency(chain)}))
        }
        "load" => {
            let i = index()?;
            let bytes = idn_common::text::unbase64_r(v["state"].as_str().unwrap_or(""))
                .map_err(|e| format!("state: {e}"))?;
            slot(chain, i)?.plugin.load(&bytes)?;
            Ok(json!({"latency": latency(chain)}))
        }
        "state" => {
            let p = &mut slot(chain, index()?)?.plugin;
            Ok(json!({"state": idn_common::text::base64(p.save()?)}))
        }
        // Its own interface: in a window of the application's (`parent`) or its own.
        "editor" => {
            let parent = Parent::parse(v["parent"].as_str())?;
            let s = slot(chain, index()?)?;
            if s.window.is_none() {
                if !s.plugin.has_editor() {
                    return Err("this plugin has no window of its own".into());
                }
                let title = v["title"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| s.plugin.name());
                let (w, h) = s.plugin.editor_size().unwrap_or((640, 480));
                let win = HostWindow::open(parent, &title, w, h)?;
                let (w, h) = s.plugin.open_editor(&win)?;
                win.resize(w, h);
                s.window = Some(win);
            }
            let handle = s.window.as_ref().map_or(0, HostWindow::handle);
            Ok(json!({"open": true, "platform": window::PLATFORM, "window": handle}))
        }
        "editor_close" => {
            let s = slot(chain, index()?)?;
            if s.window.is_some() {
                s.plugin.close_editor();
                s.window = None;
            }
            Ok(json!({"open": false}))
        }
        other => Err(format!("no command {other:?}")),
    }
}

/// Lets go of a chain's plugins (their audio side already gone), and of what they had
/// registered in the run loop.
fn drop_chain(chain: &mut Option<Chain>, rl: &RunLoop) {
    if let Some(old) = chain.take() {
        let owners: Vec<u64> = old.plugins.iter().map(|s| s.owner).collect();
        drop(old);
        for o in owners {
            rl.remove_owner(o);
        }
    }
}

fn params_json(ps: Vec<Param>) -> Value {
    Value::Array(
        ps.into_iter()
            .map(|p| json!({"id": p.id, "name": p.name, "min": p.min, "max": p.max, "default": p.default, "value": p.value, "text": p.text}))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Changes for a plugin that isn't processed (bypassed) keep one value a parameter,
    /// the newest, not every change.
    #[test]
    fn a_waiting_parameter_keeps_its_newest_value_only() {
        let q = ToAudio::default();
        for k in 0..10_000 {
            q.set(3, f64::from(k) / 10_000.0);
            q.set(7, 0.5);
        }
        let mut pending = Vec::new();
        q.take_into(&mut pending);
        assert_eq!(pending, vec![(3, 0.9999), (7, 0.5)]);
        q.take_into(&mut pending);
        assert_eq!(pending.len(), 2, "taken once");
    }

    /// The levels aren't held while a plugin processes: one hung in its processing kept
    /// them, and the chain's main thread waited for them for good.
    #[test]
    fn the_levels_are_free_while_a_plugin_processes() {
        struct Waits(std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>);
        impl Processor for Waits {
            fn process(&mut self, _io: &mut [Vec<f32>], _frames: usize) {
                let _ = self.1.send(());
                let _ = self.0.recv();
            }
        }
        let (go, wait) = channel::<()>();
        let (inside, entered) = channel::<()>();
        let levels: Levels = Arc::new(Mutex::new(vec![0.0]));
        let l = levels.clone();
        let t = std::thread::spawn(move || {
            let p: Box<dyn Processor> = Box::new(Waits(wait, inside));
            let mut procs = vec![(p, false)];
            let mut buf: Vec<Vec<f32>> = vec![Vec::new()];
            let b = ChainAudio {
                chain: 1,
                channels: 1,
                frames: 4,
                data: vec![0.5; 4],
            };
            process(1, &mut procs, &mut buf, b, &l, None)
        });
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(levels.try_lock().is_ok(), "held while the plugin runs");
        go.send(()).unwrap();
        let out = t.join().unwrap();
        assert_eq!(out.data, vec![0.5; 4]);
        assert_eq!(levels.lock().unwrap()[0], 0.5);
    }

    /// What it does to the sound, and that it is alive.
    struct Gain {
        by: f32,
        _alive: Arc<()>,
    }

    impl Processor for Gain {
        fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
            for x in io.iter_mut().flat_map(|c| &mut c[..frames]) {
                *x *= self.by;
            }
        }
    }

    /// A plugin that asks to be restarted, always or `only_once`; its first `refuses`
    /// restarts fail.
    #[derive(Default)]
    struct Asks {
        alive: Arc<()>,
        starts: u32,
        refuses: u32,
        only_once: bool,
    }

    impl Asks {
        fn gain(&self, by: f32) -> Gain {
            Gain {
                by,
                _alive: self.alive.clone(),
            }
        }
    }

    impl Plugin for Asks {
        fn name(&self) -> String {
            "Asks".into()
        }
        fn latency(&mut self) -> u32 {
            self.starts * 64
        }
        fn params(&mut self) -> Vec<Param> {
            Vec::new()
        }
        fn set_param(&mut self, _: u32, _: f64) {}
        fn save(&mut self) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
        fn load(&mut self, _: &[u8]) -> Result<(), String> {
            Ok(())
        }
        fn processor(&mut self) -> Box<dyn Processor> {
            Box::new(self.gain(2.0))
        }
        fn edits(&mut self) -> Vec<(u32, f64)> {
            Vec::new()
        }
        fn has_editor(&mut self) -> bool {
            false
        }
        fn open_editor(&mut self, _: &HostWindow) -> Result<(u32, u32), String> {
            Err("none".into())
        }
        fn close_editor(&mut self) {}
        fn take_restart(&mut self) -> bool {
            !self.only_once || self.starts == 0
        }
        fn restart(&mut self) -> Result<Box<dyn Processor>, String> {
            assert_eq!(Arc::strong_count(&self.alive), 1, "the old one is gone");
            self.starts += 1;
            if self.starts <= self.refuses {
                return Err("not now".into());
            }
            Ok(Box::new(self.gain(3.0)))
        }
    }

    /// `plugin` alone in chain 5 (mono), its processor on `audio`.
    fn chain_of(mut plugin: Asks, audio: &Sender<AudioJob>) -> Chain {
        let (ack, installed) = channel();
        let first = vec![(plugin.processor(), false)];
        audio.send(AudioJob::Install(1, first, ack)).unwrap();
        installed.recv_timeout(Duration::from_secs(5)).unwrap();
        Chain {
            plugins: vec![Slot {
                plugin: Box::new(plugin),
                owner: 1,
                bypass: false,
                window: None,
                restart: Restart::default(),
            }],
        }
    }

    /// Block 1 of 0.5 through chain 5.
    fn half_through(audio: &Sender<AudioJob>, results: &Receiver<(u64, ChainAudio)>) -> Vec<f32> {
        let block = ChainAudio {
            chain: 5,
            channels: 1,
            frames: 4,
            data: vec![0.5; 4],
        };
        audio.send(AudioJob::Block(1, block)).unwrap();
        results.recv_timeout(Duration::from_secs(5)).unwrap().1.data
    }

    /// A plugin that asks to be restarted is stopped (its processor dropped first), started
    /// again and played with its new latency; asking again at once, it waits its turn.
    #[test]
    fn a_plugin_that_asks_is_restarted() {
        let (done, results) = channel();
        let audio = audio_worker(5, done, Levels::default(), None);
        let mut c = chain_of(Asks::default(), &audio);
        let (events, heard) = channel();
        // (Its audio side is let go within a try's wait; on a busy machine, a later one's.)
        let until = Instant::now() + Duration::from_secs(5);
        while c.latency() == 0 && Instant::now() < until {
            restarts(5, &mut c, &audio, &events, None);
        }
        assert_eq!(c.latency(), 64);
        restarts(5, &mut c, &audio, &events, None);
        assert!(c.plugins[0].restart.asked, "kept for its turn");
        assert_eq!(c.latency(), 64, "not again at once");
        assert_eq!(
            half_through(&audio, &results),
            [1.5; 4],
            "the new one plays"
        );
        assert!(heard.try_recv().is_err(), "nothing failed");
    }

    /// A plugin that can't be started again is told by its place, not as its chain's end;
    /// the sound passes without it and its latency isn't counted, until a later restart of
    /// it works, which is told too.
    #[test]
    fn a_plugin_that_cant_start_again_is_left_out_until_it_can() {
        let (done, results) = channel();
        let audio = audio_worker(5, done, Levels::default(), None);
        let plugin = Asks {
            refuses: 1,
            ..Default::default()
        };
        let mut c = chain_of(plugin, &audio);
        let (events, heard) = channel();
        let next = |c: &mut Chain| -> Value {
            let until = Instant::now() + Duration::from_secs(10);
            while Instant::now() < until {
                restarts(5, c, &audio, &events, None);
                if let Ok(Msg::Json(v)) = heard.try_recv() {
                    return v;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("nothing told");
        };
        let e = next(&mut c);
        assert_eq!(e["event"], "plugin_failed");
        assert_eq!((&e["chain"], &e["index"]), (&json!(5), &json!(0)));
        assert!(e["error"].as_str().unwrap().contains("not now"), "{e}");
        assert_eq!(c.latency(), 0, "not counted while it doesn't play");
        assert_eq!(half_through(&audio, &results), [0.5; 4], "without it");
        let e = next(&mut c);
        assert_eq!(
            e,
            json!({"event": "plugin_running", "chain": 5, "index": 0})
        );
        assert_eq!(c.latency(), 128);
        assert_eq!(half_through(&audio, &results), [1.5; 4], "it plays again");
    }

    /// A plugin that couldn't be started again and doesn't ask any more is tried again once
    /// its wait is over (it stayed out for good), and then no more.
    #[test]
    fn a_plugin_that_cant_start_again_is_tried_by_itself() {
        let (done, results) = channel();
        let audio = audio_worker(5, done, Levels::default(), None);
        let plugin = Asks {
            refuses: 1,
            only_once: true,
            ..Default::default()
        };
        let mut c = chain_of(plugin, &audio);
        let (events, heard) = channel();
        let until = Instant::now() + Duration::from_secs(10);
        while c.plugins[0].restart.failed.is_none() && Instant::now() < until {
            restarts(5, &mut c, &audio, &events, None);
        }
        let r = &mut c.plugins[0].restart;
        assert!(r.failed.is_some());
        let (waits, at) = r.again.as_mut().expect("to be tried again");
        assert_eq!(waits.current(), Some(TRY_AGAIN.0));
        // Its wait over, and the least time between two restarts.
        *at = Instant::now();
        r.last = None;
        while c.plugins[0].restart.failed.is_some() && Instant::now() < until {
            restarts(5, &mut c, &audio, &events, None);
        }
        assert!(c.plugins[0].restart.failed.is_none());
        assert!(c.plugins[0].restart.again.is_none(), "nothing more to try");
        assert_eq!(half_through(&audio, &results), [1.5; 4], "it plays again");
        let told: Vec<String> = heard
            .try_iter()
            .filter_map(|m| match m {
                Msg::Json(v) => v["event"].as_str().map(str::to_owned),
                _ => None,
            })
            .collect();
        assert_eq!(told, ["plugin_failed", "plugin_running"]);
    }

    /// A chain command says which plugin couldn't be loaded.
    #[test]
    fn a_chain_that_cant_load_says_which_plugin() {
        let (audio, _jobs) = channel::<AudioJob>();
        let rl = Rc::new(RunLoop::default());
        let v = json!({"cmd": "chain", "chain": 5, "channels": 1,
            "plugins": [{"key": "other:/a#x"}]});
        let r = command(
            &v,
            &mut None,
            &rl,
            &mut 1,
            &audio,
            5,
            &Levels::default(),
            None,
        )
        .unwrap();
        assert_eq!(r["index"], 0);
        assert!(r["error"].as_str().unwrap().contains("other:/a#x"), "{r}");
    }

    /// A mono chain feeds both inputs of a stereo plugin; a mono plugin's output goes on
    /// both channels of a stereo chain.
    #[test]
    fn channels_wrap_between_chain_and_plugin() {
        let io = vec![vec![1.0f32; 4]];
        let mut inbuf = vec![vec![0.0f32; 4]; 2];
        copy_in(&io, 1, &mut inbuf, 4);
        assert!(inbuf.iter().all(|b| b == &[1.0; 4]));
        let mut io = vec![vec![0.0f32; 4]; 2];
        copy_out(&[vec![2.0f32; 4]], &mut io, 2, 3);
        assert!(io.iter().all(|b| b == &[2.0, 2.0, 2.0, 0.0]));
    }

    /// A chain that answers once and hangs again within the second is told "stuck" once
    /// the second is up; one removed while told "stuck" and made again under its number
    /// is told "stuck" when it hangs (both left out for good, no word).
    #[test]
    fn a_hung_chain_is_always_told_stuck() {
        let (done_tx, done_rx) = channel::<(u64, ChainAudio)>();
        let (events, heard) = channel::<Msg>();
        // Chain 3's threads: nothing ever answers (its jobs are kept, never read).
        let (main, _jobs) = channel::<Job>();
        let (audio, _blocks) = channel::<AudioJob>();
        let workers = BTreeMap::from([(3u32, (main, audio))]);
        let block = || {
            vec![ChainAudio {
                chain: 3,
                channels: 1,
                frames: 32,
                data: vec![0.0; 32],
            }]
        };
        let told = || -> Vec<String> {
            heard
                .try_iter()
                .filter_map(|m| match m {
                    Msg::Json(v) => v["event"].as_str().map(str::to_owned),
                    _ => None,
                })
                .collect()
        };
        let mut stuck = BTreeMap::new();
        let run_block = |seq: u64, stuck: &mut BTreeMap<u32, u64>| {
            run_block(seq, block(), &workers, &done_rx, stuck, &events, None, None)
        };
        run_block(1, &mut stuck);
        assert_eq!(told(), ["stuck"]);
        // Its late result comes: it runs again, and misses the next block, within the
        // second (told then only if the second was up already).
        done_tx.send((1, block().remove(0))).unwrap();
        run_block(2, &mut stuck);
        std::thread::sleep(Duration::from_millis(1100));
        // Left out of every block since: told once the second is up.
        run_block(3, &mut stuck);
        assert_eq!(told(), ["running", "stuck"]);
        // Removed while stuck, made again under its number, and it hangs: told.
        stuck.remove(&3);
        forget_told(3);
        run_block(4, &mut stuck);
        assert_eq!(told(), ["stuck"]);
    }

    /// While the desk has no clock to keep, a chain slower than a live block is waited for,
    /// block after block, and one still at the block before first; live, it is left out.
    #[test]
    fn a_patient_desk_gets_every_block_of_a_slow_chain() {
        let (done_tx, done_rx) = channel::<(u64, ChainAudio)>();
        let (events, _heard) = channel::<Msg>();
        let (main, _jobs) = channel::<Job>();
        let (audio, blocks) = channel::<AudioJob>();
        let workers = BTreeMap::from([(4u32, (main, audio))]);
        let slow = std::thread::spawn(move || {
            while let Ok(AudioJob::Block(seq, b)) = blocks.recv() {
                std::thread::sleep(BLOCK_LIMIT * 3);
                if done_tx.send((seq, b)).is_err() {
                    break;
                }
            }
        });
        let mut stuck = BTreeMap::new();
        let mut run = |seq: u64, patient: Option<Duration>| {
            let block = vec![ChainAudio {
                chain: 4,
                channels: 1,
                frames: 32,
                data: vec![seq as f32; 32],
            }];
            let done = run_block(
                seq, block, &workers, &done_rx, &mut stuck, &events, patient, None,
            );
            done.iter().map(|c| c.data[0]).collect::<Vec<_>>()
        };
        assert!(run(1, None).is_empty(), "left out of a live block");
        let wait = Some(Duration::from_secs(20));
        assert_eq!(run(2, wait), [2.0]);
        assert_eq!(run(3, wait), [3.0]);
        drop(workers);
        slow.join().unwrap();
    }
}
