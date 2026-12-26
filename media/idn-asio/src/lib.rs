//! IDN as an ASIO driver (spec/extensions/idn-node.md §N.14): an ASIO program (a DAW,
//! vMix, Reaper, …) gets IDN channels both ways, with no sound card and no kernel driver.
//!
//! - Its **outputs** are an IDN source named after the program (`HOST (Reaper)`), which
//!   the routing matrix routes anywhere.
//! - Its **inputs** are a routable receiver of the same name on this machine's IDN Node:
//!   whatever the matrix routes to it plays there, each transmitter through its own lane
//!   (buffer and drift correction), by site time where the site clock runs.
//! - Both wait for the **Node**: while it doesn't answer the program runs, its inputs silent
//!   and its outputs not on the network, never unencrypted. With `IDN_NODE=off` there is
//!   none to wait for: outputs only, unencrypted.
//! - Its **clock** is this machine's: a thread of its own calls the program's
//!   `bufferSwitch` every buffer and sends the outputs the moment the program has written
//!   them.
//!
//! The ASIO interface itself (the COM object hosts load, and its factory) is `object.rs`,
//! on IDN's own interface definitions (idn-asio-abi, from cwASIO's MIT headers; no
//! Steinberg SDK); it hands this crate plain values only (the `idn_asio_*` functions
//! below). Everything here also runs, and is tested, without it.
//!
//! # Safety
//!
//! Every `idn_asio_*` entry point has one contract: `p` is a driver from
//! [`idn_asio_new`] not yet freed, and each pointer argument is valid for the call (the
//! shim's own variables and buffers).
#![allow(clippy::missing_safety_doc)] // the contract is stated once, above

use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{
    AudioBlock, AudioOptions, Output, OutputConfig, Publisher, PublisherConfig, SamplePool,
};
use idn_open_protocol::audio::{Follow, LaneConfig, Mixer, RoutedLanes};
use idn_open_protocol::node::Node;
use idn_open_protocol::node::routing::{AudioReceiver, Router, RouterConfig, RouterEvent};
use serde_json::Value;
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
mod com;
/// The library's entry points on Linux (cwASIO's): `instantiateDriver`, `registerDriver`, …
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(any(windows, target_os = "linux"))]
mod object;

/// The rates offered: IDN's own (88.2 kHz, which nothing else in IDN runs at, is not:
/// a program that chose it got a rate the desk can't give).
pub const RATES: [u32; 3] = idn_open_protocol::node::rate::RATES;
/// Buffer sizes: smallest, largest, preferred (frames; powers of two between).
pub const BUFFER: (u32, u32, u32) = (32, 2048, 256);

/// The driver's settings (`asio.json` in the IDN state folder; all optional).
#[derive(Debug, Clone)]
pub struct Config {
    /// The name on the network (default: the program's, `Reaper`).
    pub name: String,
    pub inputs: u16,
    pub outputs: u16,
    /// Each input lane's buffer, ms (sound from the network).
    pub latency_ms: u32,
}

/// The driver's own instance (its registration's name): the one hosts without instances
/// load, set by `asio.json`'s top level.
pub const DEFAULT_INSTANCE: &str = "IDN";

impl Config {
    /// From `dir/asio.json` if there is one; defaults (16 × 16, 10 ms) otherwise.
    pub fn load(dir: Option<&std::path::Path>, program: &str) -> Config {
        Config::load_instance(dir, program, DEFAULT_INSTANCE)
    }

    /// Instance `instance`'s (a cwASIO host's registration name, §A.6): the default
    /// instance from `asio.json`'s top level; another from `instances.NAME`, what it
    /// leaves out from the top level, and named on the network `PROGRAM INSTANCE` (two
    /// instances in one program are two sources, not one name twice). `asio.json` is
    /// written by hand, never by a program: a damaged one is logged (its name, line and
    /// column) and left where it is for the person to mend; the defaults then.
    pub fn load_instance(dir: Option<&std::path::Path>, program: &str, instance: &str) -> Config {
        let v: Value =
            match dir.map(|d| idn_common::fsutil::load_json_readonly(&d.join("asio.json"))) {
                Some(Ok(Some(v))) => v,
                Some(Err(e)) => {
                    idn_open_protocol::log::log(&format!("idn-asio: {e}; the defaults used"));
                    Value::Null
                }
                _ => Value::Null,
            };
        // (`instances.IDN` counts too, over the top level.)
        let own = &v["instances"][instance];
        let n = |k: &str, d: u64, max: u64| {
            own[k]
                .as_u64()
                .or_else(|| v[k].as_u64())
                .unwrap_or(d)
                .clamp(0, max)
        };
        let named = |x: &Value| {
            x.as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
        };
        let name = named(&own["name"]).unwrap_or_else(|| {
            if instance == DEFAULT_INSTANCE {
                named(&v["name"]).unwrap_or_else(|| program.to_owned())
            } else {
                format!("{program} {instance}")
            }
        });
        Config {
            name,
            inputs: n("inputs", 16, 64) as u16,
            outputs: n("outputs", 16, 64) as u16,
            latency_ms: n("latency_ms", 10, 500) as u32,
        }
    }
}

/// The program's buffer switch, called by the clock: (its context, the half to process,
/// samples since start, nanoseconds of this machine's clock).
pub type Switch = unsafe extern "C" fn(*mut c_void, i32, u64, u64);

/// The network side, made at `init`: joined there, or by the thread that waits for the
/// Node ([`Driver::init_later`]), which shares it.
#[derive(Clone)]
struct Net {
    /// The program's outputs, taken by the sender for each block: none until joined.
    out: Arc<Mutex<Option<Output>>>,
    /// The driver's `out_addr` and `target_ms`.
    out_addr: Arc<Mutex<Option<(String, u16)>>>,
    target_ms: Arc<AtomicU32>,
    /// None until joined.
    joined: Arc<Mutex<Option<Joined>>>,
    /// What the router feeds (at the rate chosen), shared with its callback.
    input: Arc<Mutex<Arc<Mixer>>>,
    lanes: Arc<Mutex<RoutedLanes>>,
    /// The desk on this machine the driver's clock follows (roadmap R.26).
    desk: Arc<DeskClock>,
}

/// What a joined driver keeps on the network besides its output.
struct Joined {
    _publisher: Publisher,
    _router: Option<Router>,
}

impl Net {
    /// The output and, with a Node, the routable receiver, for a driver set up as `c`; what
    /// the program runs already takes them from then on. `Ok(false)`: `ends` was set
    /// meanwhile (the driver closed), and nothing of it stays on the network.
    fn join(
        &self,
        c: &Config,
        node: Option<Arc<Node>>,
        mdns: Option<bool>,
        ends: &AtomicBool,
    ) -> Result<bool, String> {
        let publisher = Publisher::new(PublisherConfig {
            secure: node.as_ref().map(|n| n.secure_config()),
            mdns,
            ..Default::default()
        })
        .map_err(|e| format!("IDN: {e}"))?;
        let out = (c.outputs > 0)
            .then(|| {
                Output::new(
                    &publisher,
                    OutputConfig {
                        audio_labels: (1..=c.outputs).map(|i| format!("Out {i}")).collect(),
                        ..OutputConfig::new(&c.name)
                    },
                )
            })
            .transpose()
            .map_err(|e| format!("IDN output: {e}"))?;
        let (input, lanes, desk) = (&self.input, &self.lanes, &self.desk);
        let router = match (&node, c.inputs) {
            (Some(n), k) if k > 0 => {
                let labels: Vec<String> = (1..=k).map(|i| format!("In {i}")).collect();
                let rx = Arc::new(
                    AudioReceiver::register_as(
                        n,
                        &c.name,
                        k,
                        &labels,
                        idn_open_protocol::node::routing::ReceiverKind::AsioDriver,
                    )
                    .map_err(|e| format!("IDN inputs: {e}"))?,
                );
                // Each route's lane lock to the Node, for its status and the Site Manager's.
                RoutedLanes::report_to(lanes, &rx);
                let (input, lanes2, latency) = (input.clone(), lanes.clone(), c.latency_ms);
                let (desk2, target2) = (desk.clone(), self.target_ms.clone());
                Some(
                    Router::start(n.clone(), rx, RouterConfig::default(), move |ev| {
                        match ev {
                            RouterEvent::Block(b) => {
                                let mut l = lanes2.lock_ok();
                                // Its own, unless the site sets the receiver's (§A.12).
                                let want = b.latency_ms.unwrap_or(latency);
                                // The desk on this machine shares the program's clock (R.26):
                                // its sound needs only a buffer and a block of room.
                                // (Made at the driver's own latency all the same: a lane's
                                // first block is taken to the desk's right after.)
                                let near = desk2.want_ms.load(Ordering::Relaxed);
                                let held = if b.audio.via == "machine"
                                    && near > 0
                                    && b.latency_ms.is_none()
                                {
                                    want.min(near)
                                } else {
                                    want
                                };
                                l.play(&b, Follow::Held(held), || {
                                    Some(input.lock_ok().lane(&LaneConfig {
                                        latency_ms: want,
                                        max_correction_ppm: 1000.0,
                                        ..Default::default()
                                    }))
                                });
                                // A transmitter on this machine (shared memory): the desk,
                                // whose clock the program's buffers follow.
                                if b.audio.via == "machine" {
                                    desk2.arrived(
                                        b.tx,
                                        b.audio.channels.first().map_or(0, Vec::len),
                                        b.audio.header.sample_rate,
                                    );
                                }
                                target2.store(l.target_ms(), Ordering::Relaxed);
                            }
                            RouterEvent::Gone(tx) => {
                                let mut l = lanes2.lock_ok();
                                l.gone(tx);
                                target2.store(l.target_ms(), Ordering::Relaxed);
                                drop(l);
                                desk2.gone(tx);
                            }
                            // Identify (not announced: this router leaves `identify` off) and later events.
                            _ => {}
                        }
                    })
                    .map_err(|e| format!("IDN inputs: {e}"))?,
                )
            }
            _ => None,
        };
        // (Looked at under the lock `Driver::end_wait` sets it under: a driver closed before
        // this keeps nothing, one closed after it lets go of all this itself.)
        let mut addr = self.out_addr.lock_ok();
        if ends.load(Ordering::Relaxed) {
            drop(addr);
            return Ok(false);
        }
        *addr = out.as_ref().map(|o| (o.name().to_owned(), o.port()));
        *self.out.lock_ok() = out;
        *self.joined.lock_ok() = Some(Joined {
            _publisher: publisher,
            _router: router,
        });
        Ok(true)
    }
}

/// The sound of one transmitter on this machine (through shared memory: the desk) as it
/// arrives: its frames, when, and its rate. The driver times the program's buffers by it,
/// so the desk's clock (its card, or site time) runs the program too and nothing drifts
/// between them (roadmap R.26). The first such transmitter is taken.
#[derive(Default)]
struct DeskClock {
    tx: Mutex<Option<String>>,
    /// The change count (see `write`).
    seq: AtomicU64,
    frames: AtomicU64,
    at: AtomicI64,
    rate: AtomicU32,
    /// The latency for the desk's sound once it clocks the program: one buffer of the
    /// program's, the desk's 2 ms block and 1 ms (ms; 0 before the clock starts).
    want_ms: AtomicU32,
}

impl DeskClock {
    /// A change of (frames, at, rate), as one: the count odd while it is written (one
    /// writer: the `tx` lock is held). Read as three atomics, a new time could come with
    /// the old count: the clock off by a block now and then.
    fn write(&self, f: impl FnOnce()) {
        self.seq.fetch_add(1, Ordering::Relaxed);
        // (A fence: the odd count seen before any of the new values, on every CPU.)
        std::sync::atomic::fence(Ordering::Release);
        f();
        self.seq.fetch_add(1, Ordering::Release);
    }

    fn arrived(&self, tx: &str, frames: usize, rate: u32) {
        let mut t = self.tx.lock_ok();
        if t.is_none() {
            *t = Some(tx.to_owned());
        }
        if t.as_deref() == Some(tx) {
            let now = idn_open_protocol::ptp::mono_ns();
            self.write(|| {
                self.at.store(now, Ordering::Relaxed);
                self.frames.fetch_add(frames as u64, Ordering::Relaxed);
                self.rate.store(rate, Ordering::Relaxed);
            });
        }
    }

    fn gone(&self, tx: &str) {
        let mut t = self.tx.lock_ok();
        if t.as_deref() == Some(tx) {
            *t = None;
            self.write(|| {
                self.at.store(0, Ordering::Relaxed);
                self.frames.store(0, Ordering::Relaxed);
            });
        }
    }

    /// As the pacer reads a reference clock: the three from one change (never waiting on
    /// the writer: a few tries, then nothing this time).
    fn read(&self) -> Option<(u64, i64, u32)> {
        for _ in 0..8 {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let (at, frames, rate) = (
                self.at.load(Ordering::Relaxed),
                self.frames.load(Ordering::Relaxed),
                self.rate.load(Ordering::Relaxed),
            );
            std::sync::atomic::fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == s1 {
                return (at != 0).then_some((frames, at, rate));
            }
        }
        None
    }
}

/// Samples since start and the time they were reached (ns since `epoch`), as one: the
/// count odd while they are written (one writer, the clock's thread), as the desk
/// clock's. Read as two atomics between the writes, a host could get the new count with
/// the old time, a buffer off.
#[derive(Default)]
struct Position {
    seq: AtomicU64,
    samples: AtomicU64,
    nanos: AtomicU64,
}

impl Position {
    fn set(&self, samples: u64, nanos: u64) {
        self.seq.fetch_add(1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.samples.store(samples, Ordering::Relaxed);
        self.nanos.store(nanos, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
    }

    /// The count alone (the clock's own thread, the only writer).
    fn samples(&self) -> u64 {
        self.samples.load(Ordering::Relaxed)
    }

    /// The two from one write. No lock (a host may ask from its time-critical
    /// callback): a write takes two stores, so a read tried again while one is under way
    /// settles at once, unless the writer was stopped by the system mid-write (then it
    /// gives the processor up between tries).
    fn get(&self) -> (u64, u64) {
        let mut tries = 0u32;
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            let read = (
                self.samples.load(Ordering::Relaxed),
                self.nanos.load(Ordering::Relaxed),
            );
            std::sync::atomic::fence(Ordering::Acquire);
            if s1.is_multiple_of(2) && self.seq.load(Ordering::Relaxed) == s1 {
                return read;
            }
            tries += 1;
            if tries < 64 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }
}

/// The buffers, two halves per channel, as the program reads and writes them.
struct Buffers {
    frames: usize,
    /// Per input channel, then per output channel: two halves of `frames` each.
    inputs: Vec<[Vec<f32>; 2]>,
    outputs: Vec<[Vec<f32>; 2]>,
}

thread_local! {
    /// The clock this thread is (its number, 0: none): the program's callback runs on it.
    /// Per clock, not just "a clock": a program holding two IDN drivers may stop one from
    /// the other's callback.
    static ON_CLOCK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// On an IDN driver's clock thread (any driver's: inside a program's callback).
pub(crate) fn on_a_clock() -> bool {
    ON_CLOCK.with(|c| c.get()) != 0
}

/// On another IDN driver's clock thread than `p`'s: a call to `p` that would wait for its
/// clock, or change what its clock uses, is refused there (§A.4).
pub(crate) fn on_another_clock(p: *mut c_void) -> bool {
    // SAFETY: the module's contract (`p` from `idn_asio_new`, not freed).
    on_a_clock() && !unsafe { dr(p) }.on_my_clock()
}

/// `p` has no buffers and no clock: nothing of it in use yet.
pub(crate) fn idle(p: *mut c_void) -> bool {
    // SAFETY: as above.
    let d = unsafe { dr(p) };
    !d.running() && d.buffers.lock_ok().is_none() && d.sender.lock_ok().is_none()
}

/// Clock numbers (never 0).
static CLOCKS: AtomicU64 = AtomicU64::new(1);

/// A driver handed to a thread to be dropped there.
struct SendDriver {
    _d: Box<Driver>,
}
// SAFETY: the driver is shared across threads already (its state behind locks and
// atomics); here it only moves to be dropped.
unsafe impl Send for SendDriver {}

/// The running clock.
struct Clock {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// The driver. Every entry point takes it shared, its changing state behind locks and
/// atomics: the program may call in from its own threads while another call runs (its
/// bufferSwitch reads the position while `stop` joins the clock), and a `&mut Driver`
/// alongside would be two live aliases.
pub struct Driver {
    pub config: Config,
    rate: AtomicU32,
    net: Mutex<Option<Net>>,
    error: Mutex<String>,
    buffers: Arc<Mutex<Option<Buffers>>>,
    clock: Mutex<Option<Clock>>,
    /// The thread sending the outputs.
    sender: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Ends the thread that waits for the Node, when set.
    wait_ends: Mutex<Option<Arc<AtomicBool>>>,
    /// Frames a half, while there are buffers (read without their lock: a program may ask
    /// for the latency from inside its callback).
    frames: AtomicU32,
    /// The output's name and port on the network (kept: the sender holds the output while it
    /// sends a block).
    out_addr: Arc<Mutex<Option<(String, u16)>>>,
    /// Samples since start and the time of the last buffer (ns since `epoch`).
    position: Arc<Position>,
    /// The last clock's number (its thread's `ON_CLOCK`), kept until its sender is joined.
    clock_id: AtomicU64,
    /// The lanes' largest latency target now (ms; 0: none yet), kept by the router so a
    /// host asking from its time-critical callback reads it without a lock.
    target_ms: Arc<AtomicU32>,
    /// Start, stop, buffers made or let go, the rate: one at a time (registered "Both",
    /// a program may call them from several threads at once). Never
    /// taken on the clock's own thread.
    control: Mutex<()>,
    epoch: Instant,
    /// The system's time at `epoch` (Windows: `timeGetTime`; Linux: the monotonic clock;
    /// in ns), so the positions' times are on the clock hosts compare them with: they were
    /// from the driver's start.
    base_ns: u64,
}

impl Driver {
    pub fn new(config: Config) -> Driver {
        Driver {
            config,
            rate: AtomicU32::new(48_000),
            net: Mutex::new(None),
            error: Mutex::default(),
            buffers: Arc::default(),
            clock: Mutex::new(None),
            sender: Mutex::new(None),
            wait_ends: Mutex::new(None),
            frames: AtomicU32::new(BUFFER.2),
            out_addr: Arc::default(),
            position: Arc::default(),
            clock_id: AtomicU64::new(0),
            target_ms: Arc::default(),
            control: Mutex::new(()),
            epoch: Instant::now(),
            base_ns: system_time_ns(),
        }
    }

    /// Joins the network: the output (always) and the routable receiver (with the Node).
    /// `node`: the machine's Node; `None`: without one, the output unencrypted.
    pub fn init(&self, node: Option<Arc<Node>>, mdns: Option<bool>) -> Result<(), String> {
        self.end_wait();
        let net = self.new_net();
        net.join(&self.config, node, mdns, &AtomicBool::new(false))?;
        *self.net.lock_ok() = Some(net);
        Ok(())
    }

    /// As [`init`](Self::init) for a machine whose Node doesn't answer yet: returns at once,
    /// and joins when `ask`, on a thread of its own, gives the Node (`None`: given up, as when
    /// the flag it is handed is set, at the driver's end). Until then the program's clock
    /// runs, its inputs are silent and nothing of its outputs is on the network.
    pub fn init_later(
        &self,
        mdns: Option<bool>,
        ask: impl Fn(&AtomicBool) -> Option<Arc<Node>> + Send + 'static,
    ) -> Result<(), String> {
        /// Between two tries to join through a Node that answers.
        const AGAIN: Duration = Duration::from_secs(5);
        self.end_wait();
        let (net, config) = (self.new_net(), self.config.clone());
        *self.net.lock_ok() = Some(net.clone());
        let ends = Arc::new(AtomicBool::new(false));
        *self.wait_ends.lock_ok() = Some(ends.clone());
        std::thread::Builder::new()
            .name("idn-asio-node".into())
            .spawn(move || {
                let mut said = String::new();
                while let Some(node) = ask(&ends) {
                    // (The Node may have answered just as the driver was closed.)
                    if ends.load(Ordering::Relaxed) {
                        return;
                    }
                    match net.join(&config, Some(node), mdns, &ends) {
                        Ok(false) => return,
                        Ok(true) => {
                            idn_open_protocol::log::log(
                                "idn-asio: the IDN Node answers now: on the network",
                            );
                            return;
                        }
                        Err(e) if e != said => {
                            idn_open_protocol::log::log(&format!("idn-asio: {e}; trying again"));
                            said = e;
                        }
                        Err(_) => {}
                    }
                    if !idn_open_protocol::audio::pace::sleep_unless_stopped(AGAIN, &ends) {
                        return;
                    }
                }
            })
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Whether it waits for the machine's Node, with nothing on the network meanwhile
    /// ([`init_later`](Self::init_later)).
    pub fn waiting_for_node(&self) -> bool {
        let net = self.net.lock_ok();
        net.as_ref().is_some_and(|n| n.joined.lock_ok().is_none())
    }

    /// The thread that waits for the Node, if any, ends by itself soon (never waited for: a
    /// host may be in its callback).
    fn end_wait(&self) {
        let waits = self.wait_ends.lock_ok().take();
        if let Some(ends) = waits {
            // (Not between a join's look at it and what the join keeps: `Net::join`.)
            let _addr = self.out_addr.lock_ok();
            ends.store(true, Ordering::Relaxed);
        }
    }

    /// The network side, not joined yet.
    fn new_net(&self) -> Net {
        let c = &self.config;
        Net {
            out: Arc::default(),
            out_addr: self.out_addr.clone(),
            target_ms: self.target_ms.clone(),
            joined: Arc::default(),
            input: Arc::new(Mutex::new(Mixer::new(
                self.rate(),
                c.inputs.max(1),
                &c.name,
            ))),
            lanes: Arc::default(),
            desk: Arc::default(),
        }
    }

    pub fn rate(&self) -> u32 {
        self.rate.load(Ordering::Relaxed)
    }

    /// On this driver's own clock thread (inside the program's callback).
    fn on_my_clock(&self) -> bool {
        let id = self.clock_id.load(Ordering::Acquire);
        id != 0 && ON_CLOCK.with(|c| c.get()) == id
    }

    /// The control lock (see `control`); none on any IDN driver's clock thread. Not only
    /// this driver's: a program holding two IDN drivers that stops each from the other's
    /// callback had each clock wait for the other to end, for ever. A clock thread never
    /// waits on a driver (two-driver guard, 2026-11-26).
    fn control(&self) -> Result<std::sync::MutexGuard<'_, ()>, String> {
        if on_a_clock() {
            return Err("not from inside a buffer switch".into());
        }
        Ok(self.control.lock_ok())
    }

    /// A new rate: the inputs' lanes start again at it (not while running).
    pub fn set_rate(&self, rate: u32) -> Result<(), String> {
        if !RATES.contains(&rate) {
            return Err(format!("{rate} Hz: 44.1, 48, 88.2 or 96 kHz"));
        }
        let _c = self.control()?;
        if self.running() {
            return Err("not while running".into());
        }
        if self.rate.swap(rate, Ordering::Relaxed) != rate
            && let Some(n) = self.net.lock_ok().as_ref()
        {
            // The mixer replaced under the lanes' lock: a lane made meanwhile on the old
            // mixer would stay silent.
            let mut lanes = n.lanes.lock_ok();
            *n.input.lock_ok() = Mixer::new(rate, self.config.inputs.max(1), &self.config.name);
            lanes.clear();
        }
        Ok(())
    }

    /// The buffers for `frames` a half (made for every channel).
    pub fn create_buffers(&self, frames: u32) -> Result<(), String> {
        let _c = self.control()?;
        // Made again while running (a host after a reset request, without stopping): the
        // clock first, or it keeps writing the old buffers the host no longer has, sized
        // for the old frame count. Also when refused below: the host's callbacks are gone,
        // and a clock left running sent its last buffers on and on.
        self.stop_locked();
        if !(BUFFER.0..=BUFFER.1).contains(&frames) {
            return Err(format!("buffer of {frames}: {} to {}", BUFFER.0, BUFFER.1));
        }
        let half = || [vec![0f32; frames as usize], vec![0f32; frames as usize]];
        *self.buffers.lock_ok() = Some(Buffers {
            frames: frames as usize,
            inputs: (0..self.config.inputs).map(|_| half()).collect(),
            outputs: (0..self.config.outputs).map(|_| half()).collect(),
        });
        self.frames.store(frames, Ordering::Relaxed);
        Ok(())
    }

    pub fn dispose_buffers(&self) {
        let Ok(_c) = self.control() else { return };
        self.stop_locked();
        *self.buffers.lock_ok() = None;
    }

    /// Where the program finds channel `ch`'s half `half` (input or output); null when
    /// there is no such buffer. Valid until the buffers are disposed of.
    pub fn buffer(&self, input: bool, ch: usize, half: usize) -> *mut f32 {
        let mut b = self.buffers.lock_ok();
        let Some(b) = b.as_mut() else {
            return std::ptr::null_mut();
        };
        let list = if input { &mut b.inputs } else { &mut b.outputs };
        list.get_mut(ch)
            .and_then(|h| h.get_mut(half))
            .map_or(std::ptr::null_mut(), |v| v.as_mut_ptr())
    }

    /// Latency in frames: inputs (a buffer and the lanes' target), outputs (a buffer).
    pub fn latencies(&self) -> (u32, u32) {
        let frames = self.frames.load(Ordering::Relaxed);
        // The lanes' target as they run (a desk on this machine, a latency the site set,
        // adapting), not the configured one: hosts line recordings up by it.
        // (Atomics only: a host may ask from its time-critical callback.)
        let ms = self.target_ms.load(Ordering::Relaxed);
        let ms = if ms > 0 { ms } else { self.config.latency_ms };
        let lanes = (self.rate() as u64 * ms as u64 / 1000).min(i32::MAX as u64 / 2) as u32;
        (frames.saturating_add(lanes), frames)
    }

    /// Samples since start and the time they were reached (ns).
    pub fn position(&self) -> (u64, u64) {
        self.position.get()
    }

    /// Nanoseconds of this driver's clock now.
    pub fn now_ns(&self) -> u64 {
        system_time_after(self.base_ns, self.epoch.elapsed())
    }

    /// Starts the clock: every buffer, the inputs filled, `switch(ctx, half, …)` called,
    /// the outputs sent.
    pub fn start(&self, switch: Switch, ctx: *mut c_void) -> Result<(), String> {
        // (From inside the callback: refused; a stop there waits for it to return.)
        let _c = self
            .control()
            .map_err(|_| "start the clock again after the buffer switch returns".to_owned())?;
        if self.running() {
            return Ok(());
        }
        // A sender left by a stop from inside the callback: ended first.
        if self.sender.lock_ok().is_some() {
            self.stop_locked();
        }
        let frames = self
            .buffers
            .lock_ok()
            .as_ref()
            .map(|b| b.frames)
            .ok_or("no buffers")?;
        let (rate, outputs) = (self.rate(), self.config.outputs as usize);
        let stop = Arc::new(AtomicBool::new(false));
        let (buffers, position, epoch) = (self.buffers.clone(), self.position.clone(), self.epoch);
        let base_ns = self.base_ns;
        // What times the buffers (R.26): the desk on this machine, else site time, else
        // this machine's clock.
        let desk = self.net.lock_ok().as_ref().map(|n| n.desk.clone());
        if let Some(d) = &desk {
            let buffer_ms = (frames as u64 * 1000).div_ceil(rate.max(1) as u64) as u32;
            d.want_ms.store(buffer_ms + 3, Ordering::Relaxed);
        }
        let reference: Option<idn_open_protocol::audio::pace::ClockRef> =
            desk.map(|d| Arc::new(move || d.read()) as _);
        let input = self
            .net
            .lock_ok()
            .as_ref()
            .map(|n| n.input.lock_ok().clone());
        // The program's sound out: through a channel to the sender, so a slow network never
        // holds up the program's next buffer. Bounded: a sender stuck that long loses
        // blocks rather than the machine its memory (12 MB/s grew).
        // (The clock thread fills buffers handed to it by the sender, which makes them: it
        // allocated one per channel each buffer, ~1500 a second at 32 frames, on the
        // raised-priority thread.)
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, Vec<Vec<f32>>, i64)>(64);
        let (spare_tx, spare_rx) = std::sync::mpsc::sync_channel::<Vec<Vec<f32>>>(64);
        // Blocks made now, for the clock to fill (it never allocates): about 100 ms of
        // them (8 were 5 ms at 32 frames: a sender held off by a busy program lost
        // buffers), each channel with its room.
        let blocks = (rate as usize / 10).div_ceil(frames.max(1)).clamp(8, 64);
        for _ in 0..blocks {
            let _ = spare_tx.try_send((0..outputs).map(|_| Vec::with_capacity(frames)).collect());
        }
        // The output, where it stays: one there only later (the Node answered while the
        // program ran) is sent to from the next block on.
        let out = {
            let net = self.net.lock_ok();
            net.as_ref().map(|n| n.out.clone()).unwrap_or_default()
        };
        // The buffers of blocks sent, back from the network when it has sent them, for the
        // clock's next blocks (room for the blocks in hand and those receivers still hold;
        // shared sound buffers).
        let pool = SamplePool::new(2 * blocks * outputs.max(1));
        // The clock follows site time: the buffers are cut by the site clock, which the
        // inputs' lanes and the sound's clock marks are told (idn-clock.md §C.3, §C.4).
        let paced = Arc::new(AtomicBool::new(false));
        let paced_tx = paced.clone();
        let sender = std::thread::Builder::new()
            .name("idn-asio-send".into())
            .spawn(move || {
                // As urgent as the clock that hands it the blocks: held off by a busy
                // program, its blocks reached the receivers late. (It waits for each.)
                idn_common::rt::audio_this_thread_quick();
                while let Ok((sample_rate, b, due_mono)) = rx.recv() {
                    let held = out.lock_ok();
                    let Some(o) = held.as_ref() else {
                        let _ = spare_tx.try_send(b);
                        continue;
                    };
                    // The block goes on to the network as it is (taken, not copied: code
                    // review); the clock gets an empty one in its place, from the pool.
                    let (block, empty) = to_send(&pool, sample_rate, b, frames);
                    let _ = spare_tx.try_send(empty);
                    // Stamped with the time its buffer was due on the clock that cuts
                    // them (its first sample's, counted in buffers), not the moment
                    // this thread sends it: that moves with every late wake-up, and a
                    // receiver playing by time moves its sound with it.
                    let opts = AudioOptions {
                        timestamp: Some(idn_open_protocol::api::timestamp_at(due_mono)),
                        paced_by_site: paced_tx.load(Ordering::Relaxed),
                        ..AudioOptions::default()
                    };
                    // (A panic here ended the sender, the output with it.)
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        o.send_audio(block, opts)
                    }));
                }
            })
            .map_err(|e| e.to_string())?;
        let ctx = ctx as usize;
        let stop2 = stop.clone();
        let id = CLOCKS.fetch_add(1, Ordering::Relaxed);
        self.clock_id.store(id, Ordering::Release);
        // There before its thread starts: a stop from its very first callback finds it.
        *self.clock.lock_ok() = Some(Clock {
            stop: stop.clone(),
            thread: None,
        });
        let thread = std::thread::Builder::new()
            .name("idn-asio-clock".into())
            .spawn(move || {
                ON_CLOCK.with(|c| c.set(id));
                // Above the program's own threads: it is the program's sound card. (The way
                // that never waits, and never through RealtimeKit: its limit on work
                // without a pause is the whole process's, and the program's own work runs
                // here.)
                idn_common::rt::audio_this_thread_quick();
                let mut pause = idn_common::pause::Pause::new();
                // Started again after a panic in the driver's own work (the program's
                // callback can't unwind into here: a panic there ends the host anyway).
                let beat = idn_common::heartbeat::Heartbeat::new();
                let mut runs = 0u32;
                // A block taken back from a full channel (kept across restarts), and the
                // inputs' interleaving room (made here, not in the loop).
                let mut spare: Option<Vec<Vec<f32>>> = None;
                let mut interleaved: Vec<f32> = Vec::with_capacity(
                    frames * input.as_ref().map_or(0, |m| m.channels() as usize),
                );
                idn_common::heartbeat::keep_running(
                    "the IDN ASIO driver's clock",
                    &stop2,
                    &beat,
                    || {
                        runs += 1;
                        let period =
                            Duration::from_nanos(frames as u64 * 1_000_000_000 / rate as u64);
                        let mut pacer = idn_open_protocol::audio::pace::Pacer::new(
                            "asio: the driver's",
                            "desk",
                            frames as u32,
                            rate,
                            reference.clone(),
                        );
                        let (base, base_mono) = (Instant::now(), idn_open_protocol::ptp::mono_ns());
                        // After a restart, a block in place of one the failed run held.
                        if runs > 1 && spare.is_none() {
                            spare =
                                Some((0..outputs).map(|_| Vec::with_capacity(frames)).collect());
                        }
                        // Buffers since this run started (the pacer's count), and the first
                        // one's number: 0 at the start; after a restart, on from the last
                        // position (the host's time never runs back, and the halves keep
                        // alternating).
                        let mut k: u64 = 0;
                        let k0 = if runs == 1 {
                            position.set(0, position.get().1);
                            0
                        } else {
                            idn_open_protocol::log::log(&format!(
                                "asio: the driver's clock was started again after an error ({}×)",
                                runs - 1
                            ));
                            position.samples() / frames as u64 + 1
                        };
                        while !stop2.load(Ordering::Relaxed) {
                            beat.beat();
                            // (Buffers behind their time run with no sleep between.)
                            pause.turn();
                            // In 64 bits: `period * k as u32` wrapped after 2³² buffers (33 days
                            // of 32-frame buffers), and the clock then spun without a buffer.
                            let due_mono = pacer.due(k);
                            let on_site =
                                pacer.source() == idn_open_protocol::audio::pace::Source::Site;
                            paced.store(on_site, Ordering::Relaxed);
                            if let Some(m) = &input {
                                m.set_site_paced(on_site);
                            }
                            let due = base
                                + Duration::from_nanos(
                                    due_mono.saturating_sub(base_mono).max(0) as u64
                                );
                            if let Some(d) = due.checked_duration_since(Instant::now()) {
                                if !idn_open_protocol::audio::pace::sleep_unless_stopped(d, &stop2)
                                {
                                    break;
                                }
                            } else if Instant::now() - due > period * 8 {
                                // Far behind (a stall): on from now rather than rushing.
                                k += ((Instant::now() - due).as_nanos() / period.as_nanos()) as u64;
                                continue;
                            }
                            let half = ((k0 + k) % 2) as usize;
                            let mut g = buffers.lock_ok();
                            // Gone, or made again at another size: this clock is done.
                            let Some(b) = g.as_mut().filter(|b| b.frames == frames) else {
                                break;
                            };
                            // The inputs from the routing matrix.
                            if let Some(m) = &input
                                && m.channels() > 0
                            {
                                let n = m.channels() as usize;
                                interleaved.resize(frames * n, 0.0);
                                m.fill(&mut interleaved);
                                for (c, ch) in b.inputs.iter_mut().enumerate() {
                                    for (i, v) in ch[half].iter_mut().enumerate() {
                                        *v = interleaved[i * n + c.min(n - 1)];
                                    }
                                }
                            }
                            // Let go while the program runs: it may call back into the driver
                            // (`idn_asio_buffer`, creating or disposing buffers, which stop this
                            // clock first, so the buffers can't change meanwhile), and no Rust
                            // reference to them may be live while it writes them.
                            drop(g);
                            let samples = (k0 + k) * frames as u64;
                            let now = system_time_after(base_ns, epoch.elapsed());
                            position.set(samples, now);
                            // The program reads the inputs and writes the outputs of this half.
                            // SAFETY: `ctx` is the driver object (object.rs), whose last
                            // Release stops this clock before it goes; no Rust reference to the
                            // buffers' memory is live while the program writes them.
                            unsafe { switch(ctx as *mut c_void, half as i32, samples, now) };
                            if outputs > 0 {
                                let g = buffers.lock_ok();
                                let Some(b) = g.as_ref() else { break };
                                // A block handed back by the sender (made beforehand: no
                                // allocation on this thread); none free (the network
                                // stalled): this buffer isn't sent.
                                if let Some(mut channels) =
                                    spare.take().or_else(|| spare_rx.try_recv().ok())
                                {
                                    for (to, h) in channels.iter_mut().zip(&b.outputs) {
                                        to.clear();
                                        to.extend_from_slice(&h[half]);
                                    }
                                    if let Err(e) = tx.try_send((rate, channels, due_mono)) {
                                        // Full or gone: kept for the next buffer.
                                        let (std::sync::mpsc::TrySendError::Full((_, c, _))
                                        | std::sync::mpsc::TrySendError::Disconnected((
                                            _,
                                            c,
                                            _,
                                        ))) = e;
                                        spare = Some(c);
                                    }
                                }
                            }
                            k += 1;
                        }
                    },
                );
                drop(tx);
            });
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
                self.clock.lock_ok().take();
                // (Its channel went with the closure: the sender ends.)
                let _ = sender.join();
                return Err(e.to_string());
            }
        };
        // Its thread, unless a stop from its first callback took the clock already (then it
        // ends by itself; the sender is joined by the next stop or start).
        if let Some(c) = self.clock.lock_ok().as_mut()
            && Arc::ptr_eq(&c.stop, &stop)
        {
            c.thread = Some(thread);
        }
        *self.sender.lock_ok() = Some(sender);
        Ok(())
    }

    pub fn stop(&self) {
        // From inside a callback (this driver's, or another IDN driver's in the same
        // program): only told to end, never waited for (it ends when its callback returns;
        // its sender is joined by the next stop or start, from another thread). Waiting
        // here, two drivers stopping each other from their callbacks hung both.
        if on_a_clock() {
            if let Some(c) = self.clock.lock_ok().take() {
                c.stop.store(true, Ordering::Relaxed);
            }
            return;
        }
        let _c = self.control.lock_ok();
        self.stop_locked();
    }

    /// `stop`, the control lock held (or not needed).
    fn stop_locked(&self) {
        // Taken out, then joined with no other lock held (the clock's thread calls the
        // program, which may call in here).
        let clock = self.clock.lock_ok().take();
        if let Some(mut c) = clock {
            c.stop.store(true, Ordering::Relaxed);
            if let Some(t) = c.thread.take() {
                // Called from the program's callback, on the clock's own thread: it ends
                // when the callback returns (joining itself would hang or panic). The
                // sender then ends with it, and is joined by the next stop or start.
                if self.on_my_clock() {
                    return;
                }
                let _ = t.join();
            }
        }
        // Not from the clock's own thread, even when the clock was already taken (a second
        // stop from the callback): the sender ends only when the clock's thread does, so
        // joining it there waited for ever.
        if self.on_my_clock() {
            return;
        }
        // The sender done with the output, before the next start.
        let sender = self.sender.lock_ok().take();
        if let Some(s) = sender {
            let _ = s.join();
        }
    }

    pub fn running(&self) -> bool {
        self.clock.lock_ok().is_some()
    }

    /// The output's name on the network (`HOST (Reaper)`) and its port.
    pub fn output(&self) -> Option<(String, u16)> {
        self.out_addr.lock_ok().clone()
    }

    pub fn error(&self) -> String {
        self.error.lock_ok().clone()
    }

    pub fn set_error(&self, e: String) {
        *self.error.lock_ok() = e;
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.end_wait();
        self.stop();
    }
}

// ---------------------------------------------------------------------------------------
// What the C++ shim calls (plain values only). `d` is the pointer `idn_asio_new` gave.

/// The program's name (its executable's), for the defaults.
fn program_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .map(|s| {
            let mut c = s.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        })
        .unwrap_or_else(|| "ASIO".into())
}

fn put_str(dst: *mut c_char, cap: usize, s: &str) {
    if dst.is_null() || cap == 0 {
        return;
    }
    let b: Vec<u8> = s.bytes().filter(|&c| c != 0).take(cap - 1).collect();
    // SAFETY: `dst` is non-null with `cap` bytes (checked above, the module's contract); at most
    // `cap - 1` bytes and the NUL are written.
    unsafe {
        std::ptr::copy_nonoverlapping(b.as_ptr() as *const c_char, dst, b.len());
        *dst.add(b.len()) = 0;
    }
}

/// The driver, shared: no entry point makes a `&mut` of it (the program calls from its own
/// threads while others run).
unsafe fn dr<'a>(p: *mut c_void) -> &'a Driver {
    // SAFETY: the module's contract: `p` came from `idn_asio_new` and is not yet freed.
    unsafe { &*(p as *const Driver) }
}

/// Runs a step that may fail: 1 on success; else 0, with the reason for
/// `idn_asio_error`. A panic (a bug) is a failure too: unwinding out of these functions
/// would end the program (the DAW) on the spot.
fn guarded(drv: &Driver, f: impl FnOnce(&Driver) -> Result<(), String>) -> i32 {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(drv)));
    match r {
        Ok(Ok(())) => 1,
        Ok(Err(e)) => {
            drv.set_error(e);
            0
        }
        Err(_) => {
            drv.set_error("internal error in the IDN driver".into());
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn idn_asio_new() -> *mut c_void {
    idn_asio_new_instance(DEFAULT_INSTANCE)
}

/// A driver for instance `instance` (see [`Config::load_instance`]).
pub fn idn_asio_new_instance(instance: &str) -> *mut c_void {
    // (A panic kept inside: unwinding out of an extern function aborts the host.)
    std::panic::catch_unwind(|| {
        // The IDN state folder (on Windows %LOCALAPPDATA%\idn-open-protocol, as the mixer's).
        let dir = Some(idn_common::paths::state_dir_or_temp());
        Box::into_raw(Box::new(Driver::new(Config::load_instance(
            dir.as_deref(),
            &program_name(),
            instance,
        )))) as *mut c_void
    })
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_free(p: *mut c_void) {
    if !p.is_null() {
        // SAFETY: `p` came from `Box::into_raw` in `idn_asio_new`; freed once, last.
        let d = unsafe { Box::from_raw(p as *mut Driver) };
        // The last release from inside the program's callback: the network let go on a
        // thread of its own, not on the time-critical one.
        if on_a_clock() {
            let d = SendDriver { _d: d };
            let _ = std::thread::Builder::new()
                .name("idn-asio-free".into())
                .spawn(move || drop(d));
        } else {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(d)));
        }
    }
}

/// 1 when ready, also while the machine's Node doesn't answer yet (nothing is on the
/// network until it does); else 0, with the reason in `idn_asio_error`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_init(p: *mut c_void) -> i32 {
    // SAFETY: the module's contract (`p` from `idn_asio_new`, not freed).
    guarded(unsafe { dr(p) }, |drv| {
        let app = format!("idn-asio ({})", drv.config.name);
        if idn_open_protocol::node::endpoints().is_empty() {
            idn_open_protocol::log::log(
                "idn-asio: the IDN Node is turned off: outputs only, unencrypted, no inputs from the routing matrix",
            );
            return drv.init(None, None);
        }
        match Node::connect(&app) {
            Ok(n) => drv.init(Some(Arc::new(n)), None),
            // Never unencrypted because the Node is late: joined once it answers, asked on a
            // thread of its own, and the host goes on meanwhile.
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "idn-asio: waiting for the IDN Node, nothing is sent until it answers ({e}); IDN_NODE=off in the program's environment: without it, unencrypted"
                ));
                drv.init_later(None, move |ends: &AtomicBool| {
                    let ended = || ends.load(Ordering::Relaxed);
                    idn_open_protocol::cli::node_to_send_with(&app, |_| {}, ended).map(Arc::new)
                })
            }
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_error(p: *mut c_void, buf: *mut c_char, cap: i32) {
    // SAFETY: as above.
    put_str(buf, cap.max(0) as usize, &unsafe { dr(p) }.error());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_channels(p: *mut c_void, inputs: *mut i32, outputs: *mut i32) {
    // SAFETY: as above; `inputs` and `outputs` are the shim's own variables.
    let c = &unsafe { dr(p) }.config;
    unsafe {
        *inputs = c.inputs as i32;
        *outputs = c.outputs as i32;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_channel_name(
    p: *mut c_void,
    input: i32,
    ch: i32,
    buf: *mut c_char,
    cap: i32,
) -> i32 {
    // SAFETY: as above.
    let c = &unsafe { dr(p) }.config;
    let n = if input != 0 { c.inputs } else { c.outputs } as i32;
    if ch < 0 || ch >= n {
        return 0;
    }
    put_str(
        buf,
        cap.max(0) as usize,
        &format!("IDN {} {}", if input != 0 { "In" } else { "Out" }, ch + 1),
    );
    1
}

/// # Safety
///
/// The three pointers are valid for writes (the shim's own variables).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_buffer_sizes(min: *mut i32, max: *mut i32, preferred: *mut i32) {
    // SAFETY: the shim's own variables, valid for writes.
    unsafe {
        *min = BUFFER.0 as i32;
        *max = BUFFER.1 as i32;
        *preferred = BUFFER.2 as i32;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_latencies(p: *mut c_void, input: *mut i32, output: *mut i32) {
    // SAFETY: as above; `input` and `output` are the caller's own variables.
    let drv = unsafe { dr(p) };
    let (i, o) = drv.latencies();
    unsafe {
        *input = i as i32;
        *output = o as i32;
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn idn_asio_can_rate(rate: f64) -> i32 {
    RATES.iter().any(|&r| (r as f64 - rate).abs() < 0.5) as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_rate(p: *mut c_void) -> f64 {
    // SAFETY: the module's contract (`p` from `idn_asio_new`, not freed).
    unsafe { dr(p) }.rate() as f64
}

/// 1 on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_set_rate(p: *mut c_void, rate: f64) -> i32 {
    // SAFETY: as above.
    guarded(unsafe { dr(p) }, |drv| drv.set_rate(rate.round() as u32))
}

/// 1 on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_create_buffers(p: *mut c_void, frames: i32) -> i32 {
    // SAFETY: as above.
    guarded(unsafe { dr(p) }, |drv| {
        drv.create_buffers(frames.max(0) as u32)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_buffer(
    p: *mut c_void,
    input: i32,
    ch: i32,
    half: i32,
) -> *mut f32 {
    // SAFETY: as above.
    let drv = unsafe { dr(p) };
    // A channel or half that doesn't exist: none (two entries sharing channel 0's
    // buffers).
    if ch < 0 || !(0..=1).contains(&half) {
        return std::ptr::null_mut();
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drv.buffer(input != 0, ch as usize, half as usize)
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// A step with nothing to answer, a panic in it kept from unwinding into the host.
fn quietly(drv: &Driver, f: impl FnOnce(&Driver)) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(drv))).is_err() {
        drv.set_error("internal error in the IDN driver".into());
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_dispose_buffers(p: *mut c_void) {
    // SAFETY: as above.
    quietly(unsafe { dr(p) }, |drv| drv.dispose_buffers());
}

/// 1 on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_start(p: *mut c_void, switch: Switch, ctx: *mut c_void) -> i32 {
    // SAFETY: as above; `ctx` is the shim's object, alive until it frees the driver (which stops
    // the clock first).
    guarded(unsafe { dr(p) }, |drv| drv.start(switch, ctx))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_stop(p: *mut c_void) {
    // SAFETY: the module's contract (`p` from `idn_asio_new`, not freed).
    quietly(unsafe { dr(p) }, |drv| drv.stop());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_position(p: *mut c_void, samples: *mut u64, nanos: *mut u64) {
    // SAFETY: as above; `samples` and `nanos` are the shim's own variables.
    let (s, n) = unsafe { dr(p) }.position();
    unsafe {
        *samples = s;
        *nanos = n;
    }
}

/// The system time hosts read for sample positions, in ns: `timeGetTime` on Windows, the
/// monotonic clock on Linux.
fn system_time_ns() -> u64 {
    #[cfg(windows)]
    {
        // SAFETY: no arguments; it can't fail.
        u64::from(unsafe { windows_sys::Win32::Media::timeGetTime() }) * 1_000_000
    }
    #[cfg(target_os = "linux")]
    {
        linux::monotonic_ns()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        0
    }
}

/// The program's buffer `b` as a block for the network, its channels shared with it (not
/// copied) and going back to `pool` once sent, and an empty block for the clock to fill in
/// its place: each channel a buffer of the pool's with room for `frames` (the clock fills
/// it without allocating; none is made per buffer when the pool has one back).
fn to_send(
    pool: &SamplePool,
    sample_rate: u32,
    b: Vec<Vec<f32>>,
    frames: usize,
) -> (AudioBlock, Vec<Vec<f32>>) {
    let empty = (0..b.len())
        .map(|_| {
            let mut v = pool.take(0);
            v.reserve(frames);
            v
        })
        .collect();
    let shared = b.into_iter().map(|c| pool.share(c)).collect();
    (AudioBlock::shared(sample_rate, shared), empty)
}

/// `timeGetTime`'s wrap, ns: a 32-bit count of milliseconds (every 49.7 days).
const TIME_GET_TIME_WRAP_NS: u64 = (1 << 32) * 1_000_000;

/// The system time (as [`system_time_ns`]) `elapsed` after `base_ns`: on Windows wrapped as
/// `timeGetTime` wraps, so it stays the clock hosts compare it with past the wrap.
fn system_time_after(base_ns: u64, elapsed: std::time::Duration) -> u64 {
    let ns = base_ns + elapsed.as_nanos() as u64;
    if cfg!(windows) {
        wrapped_like_time_get_time(ns)
    } else {
        ns
    }
}

/// `ns` taken modulo `timeGetTime`'s wrap.
fn wrapped_like_time_get_time(ns: u64) -> u64 {
    ns % TIME_GET_TIME_WRAP_NS
}

#[cfg(test)]
mod system_time_tests {
    use super::*;

    /// Past `timeGetTime`'s wrap the stamps start again from 0, as the host's clock does.
    #[test]
    fn stamps_wrap_as_time_get_time_does() {
        let near = TIME_GET_TIME_WRAP_NS - 5_000_000;
        assert_eq!(wrapped_like_time_get_time(near), near);
        assert_eq!(wrapped_like_time_get_time(near + 10_000_000), 5_000_000);
        let after = system_time_after(near, std::time::Duration::from_millis(10));
        if cfg!(windows) {
            assert_eq!(after, 5_000_000);
        } else {
            assert_eq!(after, near + 10_000_000);
        }
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    /// A block sent and let go by the network: its buffers are the clock's again (no new
    /// one), empty and with room for a buffer.
    #[test]
    fn a_sent_blocks_buffers_come_back_for_the_clock() {
        let pool = SamplePool::new(8);
        let frames = 64;
        let program = vec![vec![0.5f32; frames], vec![-0.5f32; frames]];
        let at: Vec<*const f32> = program.iter().map(|c| c.as_ptr()).collect();
        let (block, empty) = to_send(&pool, 48_000, program, frames);
        // Sent as it was, not copied.
        assert_eq!(block.sample_rate, 48_000);
        assert_eq!(block.channels[0].as_ptr(), at[0]);
        assert_eq!(block.channels[1][frames - 1], -0.5);
        assert_eq!(empty.len(), 2);
        assert!(empty.iter().all(|c| c.is_empty() && c.capacity() >= frames));
        // Still held by the network: nothing back yet.
        assert_eq!(pool.spare(), 0);
        drop(block);
        assert_eq!(pool.spare(), 2);
        // The next block's empty ones are those buffers.
        let (_next, again) = to_send(&pool, 48_000, empty, frames);
        assert!(again.iter().all(|c| at.contains(&c.as_ptr())));
        assert!(again.iter().all(|c| c.is_empty() && c.capacity() >= frames));
    }
}

#[cfg(test)]
mod position_tests {
    use super::Position;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A position read while the clock writes it is always one write's count and time
    /// (the new count with the old time).
    #[test]
    fn a_position_is_read_whole() {
        let p = Arc::new(Position::default());
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (p, stop) = (p.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut k = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    k += 1;
                    p.set(k * 32, k * 1000);
                }
            })
        };
        for _ in 0..200_000 {
            let (samples, nanos) = p.get();
            assert_eq!(samples / 32, nanos / 1000, "{samples} {nanos}");
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    }
}

#[cfg(test)]
mod waiting_tests {
    use super::*;
    use idn_open_protocol::input::{Input, InputConfig, InputEvent};

    unsafe extern "C" fn silent(_ctx: *mut c_void, _half: i32, _samples: u64, _ns: u64) {}

    fn until(what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Without its Node the driver runs the program with nothing on the network; joined
    /// while the program runs, its sound goes out. The wait ends with the driver.
    #[test]
    fn nothing_is_on_the_network_until_the_node_answers() {
        let d = Driver::new(Config {
            name: "ASIO waits".into(),
            inputs: 2,
            outputs: 2,
            latency_ms: 10,
        });
        let over = Arc::new(AtomicBool::new(false));
        let over2 = over.clone();
        d.init_later(Some(false), move |ends: &AtomicBool| {
            while !ends.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            over2.store(true, Ordering::Relaxed);
            None
        })
        .unwrap();
        d.create_buffers(256).unwrap();
        d.start(silent, std::ptr::null_mut()).unwrap();
        until("the program's clock runs", || d.position().0 > 0);
        assert!(d.waiting_for_node() && d.output().is_none());
        assert!(d.net.lock_ok().as_ref().unwrap().out.lock_ok().is_none());

        // (Joined as the waiting thread does, here without a Node.)
        let net = d.net.lock_ok().clone().unwrap();
        let open = AtomicBool::new(false);
        assert!(net.join(&d.config, None, Some(false), &open).unwrap());
        assert!(!d.waiting_for_node());
        let (_, port) = d.output().unwrap();
        let input = Input::open(InputConfig::new(&format!("127.0.0.1:{port}"))).unwrap();
        until("its sound goes out", || {
            matches!(
                input.recv(Duration::from_millis(100)),
                Some(InputEvent::Audio(_))
            )
        });
        assert!(!over.load(Ordering::Relaxed));
        drop(net);
        drop(d);
        until("the wait ends with the driver", || {
            over.load(Ordering::Relaxed)
        });
    }

    /// A driver closed while its thread joins keeps nothing on the network.
    #[test]
    fn a_join_after_the_end_keeps_nothing() {
        let d = Driver::new(Config {
            name: "ASIO closed".into(),
            inputs: 0,
            outputs: 2,
            latency_ms: 10,
        });
        let net = d.new_net();
        let ended = AtomicBool::new(true);
        assert!(!net.join(&d.config, None, Some(false), &ended).unwrap());
        assert!(net.out.lock_ok().is_none() && net.joined.lock_ok().is_none());
        assert!(d.output().is_none());
    }

    /// Told to do without a Node, its output is there at once.
    #[test]
    fn without_a_node_the_output_is_there_at_once() {
        let d = Driver::new(Config {
            name: "ASIO alone".into(),
            inputs: 0,
            outputs: 2,
            latency_ms: 10,
        });
        d.init(None, Some(false)).unwrap();
        assert!(!d.waiting_for_node() && d.output().is_some());
    }
}
