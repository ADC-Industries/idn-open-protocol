//! What the plugins do, the same in CLAP and VST3 (idn-routing.md §A.13).
//!
//! **IDN Send** passes its track through and sends it as the IDN source `HOST (DAW Send N)`:
//! a transmitter in every routing matrix. **IDN Return** is the routable receiver
//! `DAW Return N` on this machine's IDN Node: what the Site Manager (or the Node's panel)
//! routes to it is added to its track. `N` is the plugin's one parameter (1–64), so that
//! a project keeps its sends and returns by number in any host, without a window.
//!
//! The audio thread only copies: a send's blocks go into a ring that a pump thread sends
//! from every 2 ms (every 4 ms while the host sends nothing); the Node and the receiving
//! live on a control thread, and the audio thread takes their results without waiting
//! (`try_lock`): a send's block that finds the ring busy waits in a buffer of the audio
//! thread's own and goes in with the next one; a return's passes dry. Rendering offline
//! (faster than real time) neither sends nor returns.
//!
//! What a send sends is stamped with the time its first sample was due on the host's clock,
//! counted in samples (`host_clock`), as the ASIO driver stamps its outputs: not with the
//! moment the pump sends it.
//!
//! All a return gets is played by its place on the sample timeline, each transmitter at a
//! delay of its own (`idn_audio::timed_pull`). The host's calls take the place of a sound
//! card's: a block counts as heard when the host takes it, found from the earliest calls.
//! What the host adds after that (its own output buffer) it doesn't tell. There is no last
//! stage: the sound goes into the host's track, in floating point.

use crate::host_clock::HostClock;
use idn_audio::timed;
use idn_audio::timed_pull::{self, PullSettings, PulledOut};
use idn_audio::timed_recv::DelayMode;
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{
    AudioBlock, AudioOptions, Output, OutputConfig, Publisher, PublisherConfig, SamplePool, Samples,
};
use idn_open_protocol::node::Node;
use idn_open_protocol::node::routing::{AudioReceiver, Router, RouterConfig, RouterEvent};
use idn_sound::time::{Clock, Ns};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The numbers a plugin may take: `DAW Send 1` to `DAW Send 64`.
pub const SLOTS: std::ops::RangeInclusive<u32> = 1..=64;
/// Channels of each plugin (a stereo track).
pub const CHANNELS: usize = 2;
/// What a send's ring holds, at most (interleaved stereo frames): half a second at 96 kHz.
/// The audio thread's own buffer before it ([`SendOwn`]) holds as much.
const RING_FRAMES: usize = 48_000;
/// How often the pump sends what the ring holds.
const PUMP: Duration = Duration::from_millis(2);
/// How often the pump looks at the ring once no sound has come for [`QUIET_AFTER`] (the
/// host stopped, or not playing): the first block after it waits up to this long.
const PUMP_QUIET: Duration = Duration::from_millis(4);
/// No sound into the ring for this long: the pump looks less often ([`PUMP_QUIET`]).
const QUIET_AFTER: Duration = Duration::from_millis(500);
/// A source or receiver that couldn't be made (the IDN Node not running yet) is tried again
/// after the first of these, then after longer waits, up to the second.
const RETRY: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(5));
/// Lost blocks are logged at most this often.
const LOST_LOG_EVERY: Duration = Duration::from_secs(10);
/// The pump's blocks a send's pool keeps buffers for (64 ms of 2 ms blocks: those the
/// output and its receivers still hold).
const POOL_BLOCKS: usize = 32;

/// How a transmitter's delay is chosen: the site's figure where it sets one, exactly,
/// else what the path needs with a margin for the host's uneven calls.
fn delay_mode(site_ms: Option<u32>) -> DelayMode {
    site_ms.map_or(DelayMode::Auto, DelayMode::Set)
}

/// Which plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Send,
    Return,
}

impl Kind {
    /// `Send` or `Return`, as in the names.
    pub fn word(self) -> &'static str {
        match self {
            Kind::Send => "Send",
            Kind::Return => "Return",
        }
    }
}

static NODE: Mutex<Option<Arc<Node>>> = Mutex::new(None);

/// Uses `node` rather than connecting to the machine's (tests; a program embedding the
/// engine).
pub fn use_node(node: Arc<Node>) {
    *NODE.lock_ok() = Some(node);
}

/// The machine's IDN Node, connected once per host process (as the OBS plugin does) and
/// asked again on each use until one answers. The error: why none did.
fn node() -> Result<Arc<Node>, String> {
    let mut n = NODE.lock_ok();
    if let Some(n) = &*n {
        return Ok(n.clone());
    }
    let x = Node::connect("IDN audio plugins").map_err(|e| e.to_string())?;
    Ok(n.insert(Arc::new(x)).clone())
}

/// The Node a send takes its encryption from, of the answer `asked` for it. `None`
/// (unencrypted) only where the Node is turned off for the host's whole process (`off`,
/// `IDN_NODE=off`); one that doesn't answer yet is an error, and is asked again. (A send
/// made in a host that started before the Node went out unencrypted for good.)
fn node_for_send<T>(asked: Result<T, String>, off: bool) -> Result<Option<T>, String> {
    match asked {
        Ok(n) => Ok(Some(n)),
        Err(_) if off => Ok(None),
        Err(e) => Err(format!("waiting for the IDN Node ({e})")),
    }
}

fn log(m: &str) {
    idn_open_protocol::log::log(&format!("idn-audio-plugins: {m}"));
}

/// The host's name as it goes in the plugins' names: its own name ("REAPER", "Bitwig
/// Studio"), else the program's, without characters that names can't hold.
pub fn host_label(given: Option<&str>) -> String {
    let from_exe = || {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
    };
    let raw = given
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(from_exe)
        .unwrap_or_else(|| "DAW".into());
    let clean: String = raw
        .chars()
        .filter(|c| !matches!(c, '(' | ')' | '"' | '\\' | '/' | ':' | '|') && !c.is_control())
        .take(32)
        .collect();
    match clean.trim() {
        "" => "DAW".into(),
        s => s.to_owned(),
    }
}

/// While active: the stop flag of its threads (control, and a send's pump), and them.
type Running = (Arc<AtomicBool>, Vec<std::thread::JoinHandle<()>>);

/// A send's sound on its way from the audio thread to the pump.
struct SendRing {
    /// Interleaved frames.
    sound: VecDeque<f32>,
    /// When the ring's first sample was due (monotonic ns), while it holds any.
    front_at: i64,
}

impl std::ops::Deref for SendRing {
    type Target = VecDeque<f32>;
    fn deref(&self) -> &VecDeque<f32> {
        &self.sound
    }
}

impl std::ops::DerefMut for SendRing {
    fn deref_mut(&mut self) -> &mut VecDeque<f32> {
        &mut self.sound
    }
}

/// A send's part that is the audio thread's alone: its lock is never waited for (only a
/// start takes it too, before the host processes).
struct SendOwn {
    /// The host's clock, by the blocks it asked for.
    clock: HostClock,
    /// Interleaved frames not in the ring yet, because the pump had it. Its room is made
    /// once.
    sound: Vec<f32>,
    /// When the first of them was due (monotonic ns), while there are any.
    front_at: i64,
}

/// What one plugin instance shares between the host's threads.
pub struct Engine {
    kind: Kind,
    host: Mutex<String>,
    slot: AtomicU32,
    rate: AtomicU32,
    offline: AtomicBool,
    /// Send: the output, while one is up.
    output: Mutex<Option<Arc<Output>>>,
    /// Return: where a block goes before it is added to the track (interleaved).
    scratch: Mutex<Vec<f32>>,
    /// Return: what plays the routes (`None`: no receiver is up yet). The control thread only
    /// puts one there or takes it away.
    pulled: Mutex<Option<PulledOut>>,
    /// Send: the track's sound (interleaved), copied in by the audio thread, sent by the
    /// pump. Its room is made once: the audio thread never allocates.
    ring: Mutex<SendRing>,
    /// Send: what the audio thread keeps for itself.
    own: Mutex<SendOwn>,
    /// Send: blocks lost since the start, the pump far behind ([`Self::blocks_lost`]).
    lost: AtomicU64,
    control: Mutex<Option<Running>>,
    /// What the control thread last did, for the log and the tests.
    status: Arc<Mutex<String>>,
}

impl Engine {
    /// An instance of `kind` in the host `host` ([`host_label`]), number 1.
    pub fn new(kind: Kind, host: &str) -> Arc<Engine> {
        Arc::new(Engine {
            kind,
            host: Mutex::new(host.to_owned()),
            slot: AtomicU32::new(1),
            rate: AtomicU32::new(48_000),
            offline: AtomicBool::new(false),
            output: Mutex::new(None),
            scratch: Mutex::new(Vec::new()),
            pulled: Mutex::new(None),
            ring: Mutex::new(SendRing {
                sound: VecDeque::with_capacity(RING_FRAMES * CHANNELS),
                front_at: 0,
            }),
            own: Mutex::new(SendOwn {
                clock: HostClock::default(),
                sound: Vec::with_capacity(RING_FRAMES * CHANNELS),
                front_at: 0,
            }),
            lost: AtomicU64::new(0),
            control: Mutex::new(None),
            status: Arc::default(),
        })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// The plugin's number (1–64).
    pub fn slot(&self) -> u32 {
        self.slot.load(Ordering::Relaxed)
    }

    /// A new number: the control thread changes the source or receiver to match.
    pub fn set_slot(&self, n: u32) {
        self.slot
            .store(n.clamp(*SLOTS.start(), *SLOTS.end()), Ordering::Relaxed);
    }

    /// The host's name, once the host says it (VST3 tells it after the plugin is made); the
    /// control thread renames the source or receiver.
    pub fn set_host(&self, host: &str) {
        *self.host.lock_ok() = host.to_owned();
    }

    /// The name of the source (send: `HOST (name)` on the network) or the receiver.
    pub fn name(&self) -> String {
        format!(
            "{} {} {}",
            self.host.lock_ok(),
            self.kind.word(),
            self.slot()
        )
    }

    /// A send's port while it is up (receivers reach it there by address).
    pub fn port(&self) -> Option<u16> {
        self.output.lock_ok().as_ref().map(|o| o.port())
    }

    /// A send's blocks lost since it was activated: the pump was behind by all that the ring
    /// and the audio thread's own buffer hold.
    pub fn blocks_lost(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    /// What the control thread last did.
    pub fn status(&self) -> String {
        self.status.lock_ok().clone()
    }

    /// Rendering offline: nothing is sent or returned until it is real time again.
    pub fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::Relaxed);
    }

    /// The host starts processing at `rate` in blocks of up to `max_frames`: the control
    /// thread starts (off the audio thread).
    pub fn activate(self: &Arc<Self>, rate: u32, max_frames: usize) {
        self.deactivate();
        self.rate.store(rate.max(8000), Ordering::Relaxed);
        if self.kind == Kind::Return {
            *self.scratch.lock_ok() = vec![0.0; max_frames.max(1) * CHANNELS];
        }
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        let control = {
            let (me, stop) = (self.clone(), stop.clone());
            std::thread::Builder::new()
                .name("idn-audio-plugins".into())
                .spawn(move || me.control_loop(&stop))
        };
        match control {
            Ok(t) => threads.push(t),
            Err(e) => log(&format!("control thread: {e}")),
        }
        if self.kind == Kind::Send {
            self.ring.lock_ok().clear();
            {
                let mut own = self.own.lock_ok();
                own.sound.clear();
                own.clock = HostClock::default();
            }
            self.lost.store(0, Ordering::Relaxed);
            let (me, stop) = (self.clone(), stop.clone());
            match std::thread::Builder::new()
                .name("idn-audio-plugins-send".into())
                .spawn(move || me.pump(&stop))
            {
                Ok(t) => threads.push(t),
                Err(e) => log(&format!("send thread: {e}")),
            }
        }
        *self.control.lock_ok() = Some((stop, threads));
    }

    /// The host stops processing: the source or receiver goes away.
    pub fn deactivate(&self) {
        // (Taken out first: the lock is free while they are waited for.)
        let running = self.control.lock_ok().take();
        if let Some((stop, threads)) = running {
            stop.store(true, Ordering::Relaxed);
            for t in threads {
                let _ = t.join();
            }
        }
        *self.output.lock_ok() = None;
        self.set_pulled(None);
    }

    /// Return: what plays the routes from here on. The one before is freed here, with
    /// the lock let go: the audio thread passes a block dry at most.
    fn set_pulled(&self, pulled: Option<PulledOut>) {
        let old = std::mem::replace(&mut *self.pulled.lock_ok(), pulled);
        drop(old);
    }

    /// Keeps the source or receiver as the number says, until stopped.
    fn control_loop(&self, stop: &AtomicBool) {
        // Send: the publisher with its output. Return: the receiver and its router.
        let mut live: Option<(String, Box<dyn std::any::Any>)> = None;
        // The name last tried in vain, and when it is tried again.
        let mut failed: Option<(String, std::time::Instant)> = None;
        let mut waits = Backoff::new(RETRY.0, RETRY.1);
        while !stop.load(Ordering::Relaxed) {
            let slot = self.name();
            let retry = failed
                .as_ref()
                .is_none_or(|(s, at)| *s != slot || std::time::Instant::now() >= *at);
            if live.as_ref().map(|(s, _)| s) != Some(&slot) && retry {
                // The old one first: a return's receiver name must be free again.
                *self.output.lock_ok() = None;
                live = None;
                let made = match self.kind {
                    Kind::Send => self.start_send(),
                    Kind::Return => self.start_return(),
                };
                let note = match made {
                    Ok(x) => {
                        live = Some((slot, x));
                        failed = None;
                        waits.reset();
                        format!("{} up", self.name())
                    }
                    Err(e) => {
                        failed = Some((slot, std::time::Instant::now() + waits.next()));
                        format!("{}: {e}", self.name())
                    }
                };
                // (The same reason again and again: said once.)
                let mut status = self.status.lock_ok();
                if *status != note {
                    log(&note);
                    *status = note;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        *self.output.lock_ok() = None;
        drop(live);
    }

    /// A send's pump: every 2 ms, what the ring holds goes out as one block (every
    /// [`PUMP_QUIET`], 4 ms, while no sound has come for half a second: the host stopped).
    /// Real-time where the system allows it at once: later than the few ms a receiver holds,
    /// its sound has a hole. (Never through RealtimeKit, which starts a process and limits
    /// the host's whole process.)
    fn pump(&self, stop: &AtomicBool) {
        idn_common::rt::audio_this_thread_quick();
        let mut buf: Vec<f32> = Vec::new();
        // The blocks' buffers, back from the output once it has sent them (shared sound
        // buffers: two were made for every block).
        let pool = SamplePool::new(POOL_BLOCKS * CHANNELS);
        let mut last_sound = std::time::Instant::now();
        // The lost blocks logged so far, and when.
        let (mut said, mut said_at) = (0, None::<std::time::Instant>);
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(if last_sound.elapsed() >= QUIET_AFTER {
                PUMP_QUIET
            } else {
                PUMP
            });
            let lost = self.blocks_lost();
            if lost > said && said_at.is_none_or(|t| t.elapsed() >= LOST_LOG_EVERY) {
                log(&format!(
                    "{}: {} blocks lost, sending was held up",
                    self.name(),
                    lost - said
                ));
                (said, said_at) = (lost, Some(std::time::Instant::now()));
            }
            let front_at = {
                let mut r = self.ring.lock_ok();
                buf.clear();
                buf.extend(r.drain(..));
                r.front_at
            };
            let frames = buf.len() / CHANNELS;
            if frames == 0 {
                continue;
            }
            last_sound = std::time::Instant::now();
            let Some(out) = self.output.lock_ok().clone() else {
                continue;
            };
            let block = AudioBlock::shared(
                self.rate.load(Ordering::Relaxed),
                split(&pool, &buf, frames),
            );
            // Stamped with the time its first sample was due on the host's clock, not this
            // moment: that moves with every wake-up, and a receiver playing by time moves
            // its sound with it. (Not marked as cut by the site clock: the host's card is
            // what cuts it.)
            let opts = AudioOptions {
                timestamp: Some(idn_open_protocol::api::timestamp_at(front_at)),
                ..AudioOptions::default()
            };
            let _ = out.send_audio(block, opts);
        }
    }

    /// The source `HOST (DAW Send N)`, with the Node's site identity; an error while the
    /// Node doesn't answer ([`node_for_send`]).
    fn start_send(&self) -> Result<Box<dyn std::any::Any>, String> {
        let mut cfg = PublisherConfig::default();
        let off = idn_open_protocol::node::endpoints().is_empty();
        if let Some(n) = node_for_send(node(), off)? {
            cfg.secure = Some(n.secure_config());
            cfg.link = Some(n.link_config());
        }
        let p = Publisher::new(cfg).map_err(|e| format!("publisher: {e}"))?;
        let out = Output::new(
            &p,
            OutputConfig {
                audio_labels: vec!["L".into(), "R".into()],
                ..OutputConfig::new(&self.name())
            },
        )
        .map_err(|e| format!("output: {e}"))?;
        *self.output.lock_ok() = Some(Arc::new(out));
        Ok(Box::new(p))
    }

    /// The routable receiver `DAW Return N` on the Node, its routes played by the sound
    /// engine.
    fn start_return(&self) -> Result<Box<dyn std::any::Any>, String> {
        let node =
            node().map_err(|e| format!("a return needs the IDN Node on this machine ({e})"))?;
        let rx = Arc::new(
            AudioReceiver::register_as(
                &node,
                &self.name(),
                CHANNELS as u16,
                &[],
                idn_open_protocol::node::routing::ReceiverKind::Program,
            )
            .map_err(|e| e.to_string())?,
        );
        // Made anew with each receiver: nothing of the routes of the one before is left. What
        // plays is told to the Node, for its status and the Site Manager's.
        let rate = self.rate.load(Ordering::Relaxed);
        let (routed, out) = timed_pull::ends(rate, CHANNELS as u16, PullSettings::default());
        routed.report_to(&rx);
        self.set_pulled(Some(out));
        let router = Router::start(
            node,
            rx.clone(),
            RouterConfig {
                lossless: true,
                ..Default::default()
            },
            move |ev| match ev {
                RouterEvent::Block(b) => routed.arrived(&b, delay_mode(b.latency_ms)),
                RouterEvent::Connected(tx) => routed.connected(tx),
                RouterEvent::Gone(tx) => routed.gone(tx),
                // Identify (not announced: this router leaves `identify` off) and later events.
                _ => {}
            },
        )
        .map_err(|e| e.to_string())?;
        // The router first: it holds the receiver.
        Ok(Box::new((router, rx)))
    }

    /// The audio thread's own sound into the ring, unless the pump has the ring just now or
    /// left no room in it: then it stays for the next time.
    fn hand_over(&self, own: &mut SendOwn) {
        if own.sound.is_empty() {
            return;
        }
        let Some(mut ring) = self.ring.try_lock_ok() else {
            return;
        };
        if ring.len() + own.sound.len() > ring.capacity() {
            return;
        }
        if ring.is_empty() {
            ring.front_at = own.front_at;
        }
        ring.extend(own.sound.iter());
        own.sound.clear();
    }

    /// The audio thread, a block of `frames` frames in place: each channel holds the
    /// track's sound and keeps it (send), or gets the routed sound added (return).
    pub fn process(&self, channels: &mut [&mut [f32]], frames: usize) {
        if self.offline.load(Ordering::Relaxed) || frames == 0 {
            return;
        }
        match self.kind {
            Kind::Send => {
                // Into the audio thread's own buffer, and from there into the ring if the
                // pump doesn't have it just now, else with the next block (skipped, the
                // block was a hole in the sound: a click each time the two met). No
                // allocation: the room of both was made.
                let mut own = self.own.lock_ok();
                let now = idn_open_protocol::ptp::mono_ns();
                let rate = self.rate.load(Ordering::Relaxed);
                // (A lost block counts for the time of the next ones too.)
                let due = own.clock.block(frames, rate, now);
                self.hand_over(&mut own);
                if own.sound.len() + frames * CHANNELS > own.sound.capacity() {
                    // The pump is far behind: this block is lost.
                    self.lost.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                if own.sound.is_empty() {
                    own.front_at = due;
                }
                for i in 0..frames {
                    for c in 0..CHANNELS {
                        let ch = channels.get(c).or(channels.first());
                        own.sound.push(ch.map_or(0.0, |s| s[i]));
                    }
                }
                self.hand_over(&mut own);
            }
            Kind::Return => self.add_return(channels, frames, timed::now),
        }
    }

    /// A return's block, the time read by `now`.
    fn add_return(
        &self,
        channels: &mut [&mut [f32]],
        frames: usize,
        now: impl FnOnce() -> (Ns, Clock),
    ) {
        let (Some(mut pulled), Some(mut scratch)) =
            (self.pulled.try_lock_ok(), self.scratch.try_lock_ok())
        else {
            return;
        };
        let Some(pulled) = pulled.as_mut() else {
            return;
        };
        if scratch.len() < frames * CHANNELS {
            // A block longer than the host said (some hosts do): this once.
            scratch.resize(frames * CHANNELS, 0.0);
        }
        let buf = &mut scratch[..frames * CHANNELS];
        buf.fill(0.0);
        let (now, clock) = now();
        pulled.add_at(buf, 0, 0, now, clock);
        let n = channels.len();
        for (c, ch) in channels.iter_mut().enumerate() {
            for (i, s) in ch[..frames].iter_mut().enumerate() {
                // A mono track takes both sides.
                *s += if n == 1 {
                    0.5 * (buf[i * CHANNELS] + buf[i * CHANNELS + 1])
                } else {
                    buf[i * CHANNELS + c.min(CHANNELS - 1)]
                };
            }
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.deactivate();
    }
}

/// `frames` interleaved frames of the ring (`buf`) as one buffer per channel, each the
/// pool's: it goes back to the pool when the output has sent the block.
fn split(pool: &SamplePool, buf: &[f32], frames: usize) -> Vec<Samples> {
    (0..CHANNELS)
        .map(|c| {
            // (Every sample written.)
            let mut v = pool.take(frames);
            for (i, s) in v.iter_mut().enumerate() {
                *s = buf[i * CHANNELS + c];
            }
            pool.share(v)
        })
        .collect()
}

/// The plugin's state as saved in a project: its number, as 4 bytes (little-endian).
pub fn save_state(slot: u32) -> [u8; 4] {
    slot.to_le_bytes()
}

/// A saved state's number, if it is one.
pub fn load_state(b: &[u8]) -> Option<u32> {
    let n = u32::from_le_bytes(b.get(..4)?.try_into().ok()?);
    SLOTS.contains(&n).then_some(n)
}

/// The number's parameter as hosts show it: plain 1–64, or 0–1 normalized (VST3).
pub fn slot_to_normalized(n: u32) -> f64 {
    (n.clamp(*SLOTS.start(), *SLOTS.end()) - SLOTS.start()) as f64
        / (SLOTS.end() - SLOTS.start()) as f64
}

pub fn normalized_to_slot(v: f64) -> u32 {
    SLOTS.start() + (v.clamp(0.0, 1.0) * (SLOTS.end() - SLOTS.start()) as f64).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_numbers_and_state() {
        assert_eq!(host_label(Some("REAPER")), "REAPER");
        assert_eq!(host_label(Some("Bitwig (Studio)")), "Bitwig Studio");
        assert!(!host_label(None).is_empty());
        let e = Engine::new(Kind::Return, "REAPER");
        e.set_slot(3);
        assert_eq!(e.name(), "REAPER Return 3");
        e.set_slot(500);
        assert_eq!(e.slot(), 64);
        // (As every project saved has it.)
        assert_eq!(save_state(17), [17, 0, 0, 0]);
        assert_eq!(load_state(&[17, 0, 0, 0]), Some(17));
        assert_eq!(load_state(&[0, 0, 0, 0]), None);
        for n in SLOTS {
            assert_eq!(normalized_to_slot(slot_to_normalized(n)), n);
        }
    }

    /// The Return adds the routed sound to what the track has, in blocks longer than the host
    /// said and on a mono track too; rendering offline neither plugin takes or gives sound.
    #[test]
    fn a_return_leaves_the_tracks_own_sound() {
        let e = Engine::new(Kind::Return, "Test");
        // As active, without the control and pump threads (nothing routed to it here).
        let (_routed, out) = timed_pull::ends(48_000, 2, PullSettings::default());
        e.set_pulled(Some(out));
        *e.scratch.lock_ok() = vec![1.0; 128 * CHANNELS];
        for frames in [128, 480] {
            let (mut l, mut r) = (vec![0.25f32; frames], vec![-0.5f32; frames]);
            e.process(&mut [&mut l[..], &mut r[..]], frames);
            assert_eq!((l, r), (vec![0.25; frames], vec![-0.5; frames]));
            let mut mono = vec![0.25f32; frames];
            e.process(&mut [&mut mono[..]], frames);
            assert_eq!(mono, vec![0.25; frames]);
        }
        let e = Engine::new(Kind::Send, "Test");
        let (mut l, mut r) = (vec![0.25f32; 128], vec![-0.5f32; 128]);
        e.set_offline(true);
        e.process(&mut [&mut l[..], &mut r[..]], 128);
        assert!(e.ring.lock_ok().is_empty());
        e.set_offline(false);
        e.process(&mut [&mut l[..], &mut r[..]], 128);
        assert_eq!(e.ring.lock_ok().len(), 128 * CHANNELS);
    }

    #[test]
    fn the_site_s_delay_is_taken_as_it_is() {
        assert_eq!(delay_mode(None), DelayMode::Auto);
        assert_eq!(delay_mode(Some(25)), DelayMode::Set(25));
    }

    /// In pretend time: two transmitters, one's blocks 3 ms later on the way than the
    /// other's, click at the same moments, one on each side. The track gets both clicks
    /// together, at the delay set after they were taken, although the host calls up to 2 ms
    /// late; and it keeps its own sound.
    #[test]
    fn clicks_reach_the_track_together_at_the_delay_set() {
        use idn_audio::timed_recv::Arrival;
        use idn_sound::time::{Account, length_ns};
        const RATE: u32 = 48_000;
        const FRAMES: usize = 128;
        const MS: i64 = 1_000_000;
        const START_S: i64 = 1_000;
        const SITE: Clock = Clock::Site(0x51DE);
        let start = Ns::from(START_S) * 1_000_000_000;
        let e = Engine::new(Kind::Return, "Test");
        // As active, without the control thread.
        *e.scratch.lock_ok() = vec![0.0; FRAMES * CHANNELS];
        let (routed, out) = timed_pull::ends(RATE, 2, PullSettings::default());
        e.set_pulled(Some(out));
        let sources = [("A (Mic)", 0u16, MS), ("B (Mic)", 1, 4 * MS)];
        let mut sent = [0i64; 2];
        let mut heard = [Vec::new(), Vec::new()];
        for k in 0..1_900i64 {
            let due = length_ns(k * FRAMES as i64, RATE);
            for (&(source, to, way), sent) in sources.iter().zip(&mut sent) {
                while (*sent + 1) * 10 * MS + way <= due {
                    let first = START_S * i64::from(RATE) + *sent * 480;
                    *sent += 1;
                    let row: Vec<f32> = (0..480)
                        .map(|i| f32::from((first + i) % i64::from(RATE) == 0) * 0.8)
                        .collect();
                    let arrival = Arrival {
                        source,
                        account: &Account::taken(first, RATE, SITE),
                        trip: None,
                        channels: std::slice::from_ref(&row),
                        numbers: None,
                        map: &[(0, to)],
                        mode: delay_mode(Some(40)),
                    };
                    routed.arrived_at(&arrival, start + Ns::from(*sent * 10 * MS + way), SITE);
                }
            }
            let late = [0, 2 * MS, MS, 2 * MS][(k % 4) as usize];
            let (mut l, mut r) = (vec![0.125f32; FRAMES], vec![0.125f32; FRAMES]);
            let now = start + Ns::from(due + late);
            e.add_return(&mut [&mut l[..], &mut r[..]], FRAMES, || (now, SITE));
            for (side, heard) in [&l, &r].into_iter().zip(&mut heard) {
                for (i, x) in side.iter().enumerate() {
                    if *x > 0.5 {
                        heard.push(k * FRAMES as i64 + i as i64);
                    }
                }
                assert!(k > 15 || side.iter().all(|x| *x == 0.125));
            }
        }
        for second in 2..5 {
            let want = second * i64::from(RATE) + 40 * 48;
            let near = |heard: &Vec<i64>| {
                let near = heard.iter().copied().min_by_key(|at| (at - want).abs());
                near.expect("a click was heard")
            };
            let (a, b) = (near(&heard[0]), near(&heard[1]));
            // (The host's calls are all it has to go by: within a millisecond.)
            assert!((a - want).abs() <= 48, "{} frames off", a - want);
            assert!((a - b).abs() <= 1, "{} frames apart", a - b);
        }
    }

    /// A send without its Node isn't made, unless the Node is turned off for the process.
    #[test]
    fn a_send_waits_for_its_node() {
        let gone = || Err::<(), _>("no such file".to_owned());
        assert_eq!(
            node_for_send(gone(), false),
            Err("waiting for the IDN Node (no such file)".into())
        );
        assert_eq!(node_for_send(gone(), true), Ok(None));
        assert_eq!(node_for_send(Ok(7), false), Ok(Some(7)));
    }

    /// The pump's blocks: each channel apart, in buffers of the pool's that come back once
    /// sent and are used for the next block (none made per block).
    #[test]
    fn the_pumps_blocks_use_the_pools_buffers_again() {
        let pool = SamplePool::new(POOL_BLOCKS * CHANNELS);
        let buf: Vec<f32> = (0..8).map(|i| i as f32).collect();
        let block = split(&pool, &buf, 4);
        assert_eq!(block[0].to_vec(), [0.0, 2.0, 4.0, 6.0]);
        assert_eq!(block[1].to_vec(), [1.0, 3.0, 5.0, 7.0]);
        let at: Vec<*const f32> = block.iter().map(|c| c.as_ptr()).collect();
        drop(block);
        assert_eq!(pool.spare(), CHANNELS);
        // A shorter block in the same buffers, every sample its own.
        let again = split(&pool, &buf[..4], 2);
        assert!(again.iter().all(|c| at.contains(&c.as_ptr())));
        assert_eq!(again[0].to_vec(), [0.0, 2.0]);
        assert_eq!(again[1].to_vec(), [1.0, 3.0]);
    }

    /// The ring's first sample keeps its own time while blocks join it, and an emptied
    /// ring takes the next block's.
    #[test]
    fn a_sends_ring_knows_when_its_first_sample_was_due() {
        let e = Engine::new(Kind::Send, "Test");
        let (mut l, mut r) = (vec![0.1f32; 128], vec![0.2f32; 128]);
        let before = idn_open_protocol::ptp::mono_ns();
        e.process(&mut [&mut l[..], &mut r[..]], 128);
        let first = e.ring.lock_ok().front_at;
        assert!((before..=idn_open_protocol::ptp::mono_ns()).contains(&first));
        e.process(&mut [&mut l[..], &mut r[..]], 128);
        assert_eq!(e.ring.lock_ok().front_at, first);
        assert_eq!(e.ring.lock_ok().len(), 2 * 128 * CHANNELS);
        e.ring.lock_ok().clear();
        e.process(&mut [&mut l[..], &mut r[..]], 128);
        assert!(e.ring.lock_ok().front_at > first);
    }

    /// Blocks written while the pump has the ring are kept, and go in before the next one:
    /// every sample once and in order, stamped with the time the first was due.
    #[test]
    fn blocks_written_while_the_pump_is_busy_are_kept() {
        let e = Engine::new(Kind::Send, "Test");
        let write = |v: f32| {
            let (mut l, mut r) = (vec![v; 64], vec![-v; 64]);
            e.process(&mut [&mut l[..], &mut r[..]], 64);
        };
        let before = idn_open_protocol::ptp::mono_ns();
        {
            let ring = e.ring.lock_ok();
            write(1.0);
            let first = idn_open_protocol::ptp::mono_ns();
            write(2.0);
            write(3.0);
            assert!(ring.is_empty());
            assert!((before..=first).contains(&e.own.lock_ok().front_at));
        }
        let due = e.own.lock_ok().front_at;
        write(4.0);
        let ring = e.ring.lock_ok();
        let want: Vec<f32> = [1.0f32, 2.0, 3.0, 4.0]
            .iter()
            .flat_map(|&v| [v, -v].repeat(64))
            .collect();
        assert_eq!(ring.iter().copied().collect::<Vec<f32>>(), want);
        assert_eq!(ring.front_at, due);
        assert_eq!(e.blocks_lost(), 0);
    }

    /// A pump that never comes: the blocks past what the ring and the audio thread's own
    /// buffer hold are lost, and counted; neither buffer grows.
    #[test]
    fn blocks_past_all_room_are_counted() {
        let e = Engine::new(Kind::Send, "Test");
        let room = |e: &Engine| {
            (
                e.ring.lock_ok().capacity(),
                e.own.lock_ok().sound.capacity(),
            )
        };
        let had = room(&e);
        let fits = had.0 / (480 * CHANNELS) + had.1 / (480 * CHANNELS);
        let (mut l, mut r) = (vec![0.1f32; 480], vec![0.2f32; 480]);
        for _ in 0..fits + 7 {
            e.process(&mut [&mut l[..], &mut r[..]], 480);
        }
        assert_eq!(e.blocks_lost(), 7);
        assert_eq!(room(&e), had);
    }

    /// The audio thread's cost per block (a profile): `cargo test --release -p idn-audio-plugins
    /// block_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "a profile"]
    fn block_cost() {
        for kind in [Kind::Send, Kind::Return] {
            let e = Engine::new(kind, "Bench");
            // As active, without the control and pump threads (no network here).
            let (_routed, out) = timed_pull::ends(48_000, 2, PullSettings::default());
            e.set_pulled(Some(out));
            *e.scratch.lock_ok() = vec![0.0; 128 * CHANNELS];
            let (mut l, mut r) = (vec![0.1f32; 128], vec![0.2f32; 128]);
            let n = 200_000;
            let t = std::time::Instant::now();
            for _ in 0..n {
                e.process(&mut [&mut l[..], &mut r[..]], 128);
                if kind == Kind::Send {
                    e.ring.lock_ok().clear(); // the pump's part, not timed apart
                }
            }
            let per = t.elapsed().as_secs_f64() / n as f64;
            eprintln!(
                "{kind:?}: {:.2} us a 128-frame block ({:.3}% of the block's 2.67 ms)",
                per * 1e6,
                per / (128.0 / 48_000.0) * 100.0
            );
        }
    }

    /// A live send's whole cost, the pump included (a profile): 5 s of 128-frame blocks at
    /// real time into an output, the process's CPU over it.
    #[test]
    #[ignore = "a profile"]
    fn send_cost() {
        // SAFETY: a profile, run by itself (without the Node a send waits for it).
        unsafe { std::env::set_var("IDN_NODE", "off") };
        let cpu = || {
            let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
            let f: Vec<f64> = s
                .rsplit_once(')')
                .map(|(_, r)| {
                    r.split_whitespace()
                        .filter_map(|x| x.parse().ok())
                        .collect()
                })
                .unwrap_or_default();
            (f.get(11).copied().unwrap_or(0.0) + f.get(12).copied().unwrap_or(0.0)) / 100.0
        };
        let e = Engine::new(Kind::Send, "Bench");
        e.activate(48_000, 128);
        idn_common::testing::wait_until(std::time::Duration::from_secs(2), || e.port().is_some());
        let (mut l, mut r) = (vec![0.1f32; 128], vec![0.2f32; 128]);
        let (c0, t0) = (cpu(), std::time::Instant::now());
        let mut next = t0;
        while t0.elapsed() < std::time::Duration::from_secs(5) {
            e.process(&mut [&mut l[..], &mut r[..]], 128);
            next += std::time::Duration::from_micros(2667);
            if let Some(d) = next.checked_duration_since(std::time::Instant::now()) {
                std::thread::sleep(d);
            }
        }
        let used = cpu() - c0;
        eprintln!(
            "a live send (process, pump, output): {:.1}% of a core",
            used / t0.elapsed().as_secs_f64() * 100.0
        );
        e.deactivate();
    }
}
