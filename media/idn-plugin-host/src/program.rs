//! The `idn-plugin-host` program ([`main_with`]): CLAP and VST3 plugins in a process of
//! their own, driven by the mixing desk over standard input and output
//! ([`protocol`](crate::protocol)). Each chain
//! has two threads: its main thread, where its plugins are made, told, saved and where
//! their own windows live (with the timers and descriptors those register), and its audio
//! thread, which only processes. A plugin's window can then repaint without making its
//! sound late. The chains of a block run at once on their audio threads (
//! on one thread, ten heavy plugins filled the block).

use idn_common::backoff::Backoff;
use idn_common::rt as priority;
use idn_common::sync::LockOk as _;
mod audio;
mod blocks;
mod clap;
mod commands;
mod cost;
mod fade;
mod main_thread;
mod runloop;
mod said;
mod scan;
mod vst3;
mod window;

use crate::protocol::{
    ChainAudio, Frames, Msg, Outgoing, RawFrame, SHM_BUSY_CHAINS, SHM_BYTES, SHM_ITEM_BYTES,
    SHM_SLOT_BYTES, SHM_SLOTS, parse_chains_into, put_chains, shm_busy, shm_get, shm_inputs,
    shm_put, shm_results,
};
use audio::audio_worker;
use blocks::{forget_told, run_block};
use fade::{Fade, Fades, Place};
use main_thread::main_worker;
use runloop::RunLoop;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufReader, BufWriter};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use window::HostWindow;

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
    /// How long it sounds on after its input went silent, samples (`u32::MAX`: for ever);
    /// `None`: it reports no tail.
    fn tail(&mut self) -> Option<u32> {
        None
    }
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

/// In the place of a plugin that isn't loaded (`leave_out`): nothing in it, until one is put
/// there (`fit`).
struct Absent;

/// Why a plugin that isn't loaded can't be asked anything.
const ABSENT: &str = "this plugin isn't loaded: its strip plays without it";

impl Plugin for Absent {
    fn name(&self) -> String {
        String::new()
    }
    fn latency(&mut self) -> u32 {
        0
    }
    fn params(&mut self) -> Vec<Param> {
        Vec::new()
    }
    fn set_param(&mut self, _id: u32, _value: f64) {}
    fn save(&mut self) -> Result<Vec<u8>, String> {
        Err(ABSENT.into())
    }
    fn load(&mut self, _state: &[u8]) -> Result<(), String> {
        Err(ABSENT.into())
    }
    fn processor(&mut self) -> Box<dyn Processor> {
        Box::new(Dry)
    }
    fn edits(&mut self) -> Vec<(u32, f64)> {
        Vec::new()
    }
    fn has_editor(&mut self) -> bool {
        false
    }
    fn open_editor(&mut self, _win: &HostWindow) -> Result<(u32, u32), String> {
        Err(ABSENT.into())
    }
    fn close_editor(&mut self) {}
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

/// A chain's plugins on its main thread.
struct Chain {
    plugins: Vec<Slot>,
    /// What its plugins are made for, one put in later too.
    channels: usize,
    rate: f64,
    block: usize,
    fades: Fades,
    /// Its place among the chains whose cost is told, once it plays.
    listed: Option<cost::Listed>,
}

struct Slot {
    plugin: Box<dyn Plugin>,
    /// No plugin in it ([`Absent`]).
    empty: bool,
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

impl Slot {
    /// One for `plugin` (`None`: an empty one).
    fn new(plugin: Option<Box<dyn Plugin>>, owner: u64, bypass: bool) -> Slot {
        Slot {
            empty: plugin.is_none(),
            plugin: plugin.unwrap_or_else(|| Box::new(Absent)),
            owner,
            bypass,
            window: None,
            restart: Restart::default(),
        }
    }
}

impl Chain {
    fn new(plugins: Vec<Slot>, channels: usize, rate: f64, block: usize) -> Chain {
        Chain {
            plugins,
            channels,
            rate,
            block,
            fades: Fades::new(channels, block, rate),
            listed: None,
        }
    }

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

    /// Each plugin's tail ([`Plugin::tail`]), by place (one that couldn't be started again
    /// isn't asked: none).
    fn tails(&mut self) -> Vec<Option<u32>> {
        self.plugins
            .iter_mut()
            .map(|p| match p.restart.failed {
                Some(_) => None,
                None => p.plugin.tail(),
            })
            .collect()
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
    Install(usize, Vec<Place>, Sender<()>),
    /// The sound passes plugin `.0` (true), or goes through it, over the fade.
    Bypass(usize, bool, Fade),
    /// Plugin `.0`'s processor dropped there ([`Dry`] in its place), then told.
    Take(usize, Sender<()>),
    /// Plugin `.0`'s new processor, and whether it is bypassed; it comes in over the fade.
    Put(usize, Box<dyn Processor>, bool, Fade),
}

/// Work for a chain's main thread: a command, answered on the sender.
/// A chain's command and its request's id: the chain's thread answers it itself.
type Job = RawFrame;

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
    // (What this thread has to say is written by another.)
    said::ready();
    // This thread hands the blocks out and gathers them: as urgent as the audio threads.
    priority::audio_this_thread();
    let mut input = BufReader::new(std::io::stdin().lock());
    // Answers, results and events all go out through one writer.
    let (out_tx, out_rx) = channel::<Msg>();
    std::thread::spawn(move || {
        priority::audio_this_thread();
        if Outgoing::new(BufWriter::new(pipe)).run(&out_rx).is_err() {
            idn_common::log::exit(0);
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
    // How often the plugins' cost is told, once the desk asked for it (`cost`).
    let mut costs_every: Option<Arc<AtomicU64>> = None;
    let mut frames = Frames::default();
    while let Ok(f) = frames.next(&mut input) {
        // A chain's command: to its main thread as it came (a new chain gets its threads),
        // answered there when it is done: waiting here held up every chain's audio while
        // one built a plugin or painted its editor (up to 30 s dry).
        if let Some(to) = f.for_chain() {
            let n = to.chain;
            if to.makes && !workers.contains_key(&n) {
                let levels = Levels::default();
                // Its place for notes, if one is free (and shared memory is in use): else a
                // crash in it isn't tied to a plugin.
                let lane = lanes.iter().position(|t| Arc::strong_count(t) == 1);
                let note_for = |main: bool| {
                    shm.clone().zip(lane).map(|(region, l)| Note {
                        region,
                        at: shm_busy(l, main),
                        _lane: lanes[l].clone(),
                    })
                };
                let audio = audio_worker(n, done_tx.clone(), levels.clone(), note_for(false));
                let main = main_worker(n, audio.clone(), out_tx.clone(), levels, note_for(true));
                workers.insert(n, (main, audio));
                stuck.remove(&n);
                forget_told(n);
            }
            let refused = match workers.get(&n) {
                None => Some((f, "no such chain")),
                Some((w, _)) => {
                    let e = w.send(f).err();
                    e.map(|e| (e.0, "the chain's thread stopped"))
                }
            };
            if to.removes && workers.remove(&n).is_some() {
                stuck.remove(&n);
                forget_told(n);
            }
            if let Some((f, why)) = refused {
                let id = match f.parse() {
                    Ok(Msg::Json(v)) => v["id"].clone(),
                    _ => Value::Null,
                };
                let answer = Msg::Json(json!({"error": why, "id": id}));
                if out_tx.send(answer).is_err() {
                    break;
                }
            }
            continue;
        }
        let Ok(m) = f.parse() else {
            break;
        };
        let reply = match m {
            // (Never read: what `made` makes comes as JSON.)
            Msg::Made(_) => continue,
            Msg::Json(v) => {
                let id = v["id"].clone();
                let cmd = v["cmd"].as_str().unwrap_or("").to_owned();
                let mut r = match cmd.as_str() {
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
                    "cost" => cost::asked(&v, &mut costs_every, &out_tx),
                    other => json!({"error": format!("no command {other:?}")}),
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

#[cfg(test)]
mod tests;
