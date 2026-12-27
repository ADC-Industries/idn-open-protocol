//! The driver: its settings, buffers, rate and latencies, and how it joins the network. Its
//! clock is `clock`, the network side `net`, the desk it follows `desk_clock`.

mod clock;
mod desk_clock;
mod net;
mod position;

pub(crate) use clock::{on_a_clock, on_another_clock};

use crate::c_functions::dr;
use crate::{BUFFER, Config, RATES};
use desk_clock::DeskClock;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{Output, Publisher};
use idn_open_protocol::audio::{Mixer, RoutedLanes};
use idn_open_protocol::node::Node;
use idn_open_protocol::node::routing::Router;
use position::{Position, system_time_after, system_time_ns};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

/// The buffers, two halves per channel, as the program reads and writes them.
struct Buffers {
    frames: usize,
    /// Per input channel, then per output channel: two halves of `frames` each.
    inputs: Vec<[Vec<f32>; 2]>,
    outputs: Vec<[Vec<f32>; 2]>,
}

/// `p` has no buffers and no clock: nothing of it in use yet.
pub(crate) fn idle(p: *mut c_void) -> bool {
    // SAFETY: as above.
    let d = unsafe { dr(p) };
    !d.running() && d.buffers.lock_ok().is_none() && d.sender.lock_ok().is_none()
}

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

    /// The control lock (see `control`); none on any IDN driver's clock thread. Not only
    /// this driver's: a program holding two IDN drivers that stops each from the other's
    /// callback had each clock wait for the other to end, for ever. A clock thread never
    /// waits on a driver.
    fn control(&self) -> Result<std::sync::MutexGuard<'_, ()>, String> {
        if on_a_clock() {
            return Err("not from inside a buffer switch".into());
        }
        Ok(self.control.lock_ok())
    }

    /// A new rate: the inputs' lanes start again at it (not while running).
    pub fn set_rate(&self, rate: u32) -> Result<(), String> {
        if !RATES.contains(&rate) {
            return Err(format!("{rate} Hz: 44.1, 48 or 96 kHz"));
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
