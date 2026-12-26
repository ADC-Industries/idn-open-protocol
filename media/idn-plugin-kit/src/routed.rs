//! The routed side: a routable receiver on the IDN Node (spec/extensions/idn-routing.md),
//! offered in the IDN Site Manager's routing matrix under its name, playing whatever is
//! routed to it: each transmitter through its own lane (buffer and drift servo), summed,
//! handed to the host in 10 ms blocks on the host's clock.

use crate::frame::AudioFrame;
use crate::settings::RoutedSettings;
use crate::{info, warn};
use idn_common::sync::LockOk as _;
use idn_open_protocol::audio::{Follow, LaneConfig, Mixer, RoutedLanes};
use idn_open_protocol::node::routing::{AudioReceiver, Router, RouterConfig, RouterEvent};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The buffer with low latency on.
pub const LOW_LATENCY_MS: u32 = 30;
/// The buffer otherwise.
pub const LATENCY_MS: u32 = 60;
/// The rate of what is handed to the host.
pub const RATE: u32 = 48_000;
/// Frames per block handed to the host (10 ms).
pub const BLOCK: usize = 480;
/// Behind by more than this, the pump skips to now instead of catching up.
const CATCH_UP: Duration = Duration::from_millis(200);

/// Where the routed side's blocks go: the host's layer, on the pump's thread.
pub type AudioSink = Box<dyn FnMut(&AudioFrame<'_>) + Send>;

/// One routed receiver. Dropping it stops it.
pub struct RoutedSide {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// What the running thread was started with (name, channels, lossless): a change of
    /// low latency alone changes `latency_ms` live instead.
    running: Option<(String, u16, bool)>,
    latency_ms: Arc<AtomicU32>,
}

impl Default for RoutedSide {
    fn default() -> Self {
        Self::new()
    }
}

impl RoutedSide {
    pub fn new() -> Self {
        RoutedSide {
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            running: None,
            latency_ms: Arc::new(AtomicU32::new(LATENCY_MS)),
        }
    }

    /// Runs with `cfg`, its blocks into `sink`: started (again) unless a live receiver
    /// already runs with the same name, channels and lossless choice (`sink` then
    /// unused); low latency is taken live.
    pub fn update(&mut self, cfg: &RoutedSettings, sink: AudioSink) {
        // 30 ms, not idn-audio's 10: a host's audio thread may work in ticks of about
        // 21 ms (OBS: 1024 samples) and buffer on its own, so a 10 ms lane under it
        // underran for good and gained nothing.
        self.latency_ms.store(
            if cfg.low_latency {
                LOW_LATENCY_MS
            } else {
                LATENCY_MS
            },
            Ordering::Relaxed,
        );
        // Only low latency changed: the running receiver takes it live (a 590 ms gap
        // when it started over).
        let key = (cfg.name.clone(), cfg.channels, cfg.lossless);
        // (A thread that ended, its router not started, isn't running: started again.)
        let alive = self.thread.as_ref().is_some_and(|t| !t.is_finished());
        if alive && self.running.as_ref() == Some(&key) {
            return;
        }
        self.stop();
        self.running = Some(key);
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        let latency = self.latency_ms.clone();
        let (name, channels, lossless) = (cfg.name.clone(), cfg.channels, cfg.lossless);
        self.thread = std::thread::Builder::new()
            .name("idn-kit-routed".into())
            .spawn(move || run(name, channels, latency, lossless, sink, stop))
            .ok();
    }

    /// Stops the receiver and waits for its thread.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for RoutedSide {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The receiver's life: offered on the Node, routes received into lanes, 10 ms blocks
/// to the host on its clock.
fn run(
    name: String,
    channels: u16,
    latency: Arc<AtomicU32>,
    lossless: bool,
    mut sink: AudioSink,
    stop: Arc<AtomicBool>,
) {
    let latency_ms = latency.load(Ordering::Relaxed);
    // The Node not there yet (the host started first at log-on, the Node restarting):
    // tried again every 5 s, said once; the source stayed silent until its settings
    // changed before.
    let mut said = false;
    let (node, rx) = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let why = match crate::node() {
            None => "needs the IDN Node on this machine".to_owned(),
            Some(node) => match AudioReceiver::register_as(
                &node,
                &name,
                channels,
                &[],
                idn_open_protocol::node::routing::ReceiverKind::Program,
            ) {
                Ok(r) => break (node, Arc::new(r)),
                Err(e) => e.to_string(),
            },
        };
        if !said {
            warn(&format!(
                "routed audio {name:?}: {why} (trying again every 5 s)"
            ));
            said = true;
        }
        for _ in 0..50 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    info(&format!(
        "routed audio {name:?}: {channels} channel(s), {latency_ms} ms buffer, offered on the IDN Node"
    ));
    let mixer = Mixer::new(RATE, channels, crate::host().name);
    let lanes: Arc<Mutex<RoutedLanes>> = Arc::default();
    // Each route's lane lock to the Node, for its status and the Site Manager's.
    RoutedLanes::report_to(&lanes, &rx);
    let _router = {
        let (lanes, mixer, latency) = (lanes.clone(), mixer.clone(), latency.clone());
        let cfg = RouterConfig {
            lossless,
            ..Default::default()
        };
        match Router::start(node, rx, cfg, move |ev| match ev {
            RouterEvent::Block(b) => {
                // The receiver's own, unless the site sets it (§A.12); never under the
                // low-latency 30 ms, which a host's 21 ms audio ticks need.
                let mut l = lanes.lock_ok();
                let want = b
                    .latency_ms
                    .map_or(latency.load(Ordering::Relaxed), |ms| ms.max(LOW_LATENCY_MS));
                l.play(&b, Follow::Held(want), || {
                    Some(mixer.lane(&LaneConfig {
                        latency_ms: want,
                        max_correction_ppm: 1000.0,
                        ..Default::default()
                    }))
                });
            }
            RouterEvent::Gone(tx) => {
                lanes.lock_ok().gone(tx);
            }
            // Identify (not announced: this router leaves `identify` off) and later events.
            _ => {}
        }) {
            Ok(r) => r,
            Err(e) => {
                warn(&format!("routed audio {name:?}: {e}"));
                return;
            }
        }
    };
    // The pump: a block every 10 ms, its timestamp counted in samples from the start on
    // the host's clock, so sleeping late never bends the timing.
    let ch = channels as usize;
    let mut mix = vec![0f32; BLOCK * ch];
    let mut planar = vec![vec![0f32; BLOCK]; ch];
    let (t0, ns0) = (Instant::now(), (crate::host().clock_ns)());
    let mut n: u64 = 0;
    let mut playing_ms = latency_ms;
    // Underruns and what they added, in the log when they change (at most once a minute).
    let (mut next_note, mut noted) = (Instant::now() + Duration::from_secs(60), 0u64);
    while !stop.load(Ordering::Relaxed) {
        let want_ms = latency.load(Ordering::Relaxed);
        if want_ms != playing_ms {
            for (_, lane) in lanes.lock_ok().iter() {
                lane.set_latency(want_ms);
            }
            info(&format!("routed audio {name:?}: {want_ms} ms buffer"));
            playing_ms = want_ms;
        }
        // (The lanes taken out with a try, else at the next block, and let go before the
        // host's log: the routes' threads waited for the log, and this block for a push.)
        if Instant::now() >= next_note
            && let Some(held) = lanes.try_lock_ok().map(|l| l.handles())
        {
            let figures: Vec<_> = held.iter().map(|(tx, x)| (tx, x.stats())).collect();
            let underruns: u64 = figures.iter().map(|(_, st)| st.underruns).sum();
            if underruns != noted {
                let detail: Vec<String> = figures
                    .iter()
                    .map(|(tx, st)| {
                        format!(
                            "{tx}: {} underruns, +{:.0} ms after underruns, {}",
                            st.underruns,
                            st.margin_ms,
                            st.lock_state().state()
                        )
                    })
                    .collect();
                info(&format!("routed audio {name:?}: {}", detail.join("; ")));
                noted = underruns;
            }
            next_note = Instant::now() + Duration::from_secs(60);
        }
        let due = t0 + Duration::from_micros(n * 10_000);
        let now = Instant::now();
        if let Some(d) = due.checked_duration_since(now) {
            std::thread::sleep(d);
        } else if now.duration_since(due) > CATCH_UP {
            // Far behind (a stall, the machine asleep): on from now, not every missed
            // block at once into the host's buffer.
            n = (now.duration_since(t0).as_micros() / 10_000) as u64;
        }
        mixer.fill(&mut mix);
        for (i, frame) in mix.chunks_exact(ch).enumerate() {
            for (c, v) in frame.iter().enumerate() {
                planar[c][i] = *v;
            }
        }
        sink(&AudioFrame {
            sample_rate: RATE,
            timestamp_ns: ns0 + n * 10_000_000,
            channels: &planar[..],
        });
        n += 1;
    }
    info(&format!("routed audio {name:?}: stopped"));
}
