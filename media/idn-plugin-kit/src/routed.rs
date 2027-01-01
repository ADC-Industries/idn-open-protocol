//! The routed side: a routable receiver on the IDN Node (spec/extensions/idn-routing.md),
//! offered in the IDN Site Manager's routing matrix under its name, playing whatever is
//! routed to it: summed and handed to the host in 10 ms blocks on the host's clock.
//!
//! It is all played by its place on the sample timeline ([`Timed`]; where a transmitter
//! says no place, its samples are counted, `idn_sound::counted`): each transmitter at its
//! own delay, from the moment its samples were taken to the moment the host's block is
//! stamped with, and the sound engine's last stage under all of them.

use crate::frame::AudioFrame;
use crate::settings::RoutedSettings;
use crate::{info, warn};
use idn_audio::places::Places;
use idn_audio::timed;
use idn_audio::timed_recv::{self, Arrival, DelayMode, ReceiveSettings, Receiver, ReceiverOut};
use idn_common::sync::LockOk as _;
use idn_open_protocol::node::routing::{AudioReceiver, Router, RouterConfig, RouterEvent};
use idn_sound::last::{Last, LastSettings};
use idn_sound::time::{Clock, Ns};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The least delay taken from the site, in ms: a host's audio thread may work in ticks of
/// about 21 ms (OBS: 1024 samples) and buffer on its own.
const LEAST_MS: u32 = 30;
/// The rate of what is handed to the host.
pub const RATE: u32 = 48_000;
/// Frames per block handed to the host (10 ms).
pub const BLOCK: usize = 480;
/// Behind by more than this, the pump skips to now instead of catching up.
const CATCH_UP: Duration = Duration::from_millis(200);

/// A block counts as heard this long after the moment it is due, in
/// nanoseconds: the pump, which wakes a little late, still makes it before then.
const HEARD_NS: i64 = 2_000_000;

/// Where the routed side's blocks go: the host's layer, on the pump's thread.
pub type AudioSink = Box<dyn FnMut(&AudioFrame<'_>) + Send>;

/// One routed receiver. Dropping it stops it.
pub struct RoutedSide {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// What the running thread was started with (name, channels, lossless): a change of
    /// low latency alone is taken live instead.
    running: Option<(String, u16, bool)>,
    low_latency: Arc<AtomicBool>,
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
            low_latency: Arc::default(),
        }
    }

    /// Runs with `cfg`, its blocks into `sink`: started (again) unless a live receiver
    /// already runs with the same name, channels and lossless choice (`sink` then
    /// unused); low latency is taken live.
    pub fn update(&mut self, cfg: &RoutedSettings, sink: AudioSink) {
        self.low_latency.store(cfg.low_latency, Ordering::Relaxed);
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
        let low_latency = self.low_latency.clone();
        let (name, channels, lossless) = (cfg.name.clone(), cfg.channels, cfg.lossless);
        self.thread = std::thread::Builder::new()
            .name("idn-kit-routed".into())
            .spawn(move || run(name, channels, low_latency, lossless, sink, stop))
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

/// How a transmitter's delay is chosen: the site's figure where it sets one (at least
/// [`LEAST_MS`]), else what the path needs, with a margin unless low latency is on.
fn delay_mode(site_ms: Option<u32>, low_latency: bool) -> DelayMode {
    match site_ms {
        Some(ms) => DelayMode::Set(ms.max(LEAST_MS)),
        None if low_latency => DelayMode::Lowest,
        None => DelayMode::Auto,
    }
}

/// For the log: how the delay is chosen where the site sets none.
fn delay_words(low_latency: bool) -> &'static str {
    if low_latency {
        "the lowest delay the path allows"
    } else {
        "the delay the path needs, with a margin"
    }
}

/// The pump's side of the sound engine: what the transmitters' sound adds to each
/// block, and the last stage of all.
struct Timed {
    out: ReceiverOut,
    last: Last,
}

impl Timed {
    fn new(channels: u16) -> (Receiver, Timed) {
        let (receiver, out) = timed_recv::ends(RATE, channels, ReceiveSettings::default());
        let last = Last::new(RATE, usize::from(channels), LastSettings::default());
        (receiver, Timed { out, last })
    }

    /// Adds to `mix` (`channels` side by side), the block made `late_ns` after it was due,
    /// at `now`, read from `clock`.
    fn add_at(&mut self, mix: &mut [f32], channels: usize, late_ns: i64, now: Ns, clock: Clock) {
        let latency_ns = (HEARD_NS - late_ns).max(0) + self.last.delay_ns();
        self.out.add_at(mix, channels, latency_ns, now, clock);
    }
}

/// The receiver's life: offered on the Node, the routes' sound played in 10 ms blocks to the
/// host on its clock.
fn run(
    name: String,
    channels: u16,
    low_latency: Arc<AtomicBool>,
    lossless: bool,
    mut sink: AudioSink,
    stop: Arc<AtomicBool>,
) {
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
    let mut playing_low = low_latency.load(Ordering::Relaxed);
    info(&format!(
        "routed audio {name:?}: {channels} channel(s), {}, offered on the IDN Node",
        delay_words(playing_low)
    ));
    let (receiver, mut engine) = Timed::new(channels);
    // Each route's playout to the Node, for its status and the Site Manager's, with the
    // receiver's need to the site and the site's floor for it (§A.14).
    let of = receiver.clone();
    rx.playouts_from(move |tx| of.playout(tx));
    let of = receiver.clone();
    rx.need_from(move |floor| {
        of.follow_floor(floor);
        of.need_ms().map(|ms| ms.ceil() as u32)
    });
    let _router = {
        let (receiver, low_latency) = (receiver.clone(), low_latency.clone());
        let places = Mutex::new(Places::default());
        let cfg = RouterConfig {
            lossless,
            ..Default::default()
        };
        match Router::start(node, rx, cfg, move |ev| match ev {
            RouterEvent::Block(b) => {
                let (now, clock) = timed::now();
                let account = places.lock_ok().of(b.tx, b.audio, now);
                let arrival = Arrival {
                    source: b.tx,
                    account: &account,
                    trip: b.audio.trip,
                    channels: &b.audio.channels,
                    numbers: b.numbers,
                    map: b.map,
                    mode: delay_mode(b.latency_ms, low_latency.load(Ordering::Relaxed)),
                };
                receiver.arrived_at(&arrival, now, clock);
            }
            RouterEvent::Connected(tx) => places.lock_ok().connected(tx),
            RouterEvent::Gone(tx) => {
                receiver.gone(tx);
                places.lock_ok().gone(tx);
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
    // What was missing and covered, in the log when it changes (at most once a minute).
    let (mut next_note, mut covered) = (Instant::now() + Duration::from_secs(60), 0u64);
    while !stop.load(Ordering::Relaxed) {
        // (The routes take it with their next blocks.)
        let low = low_latency.load(Ordering::Relaxed);
        if low != playing_low {
            info(&format!("routed audio {name:?}: {}", delay_words(low)));
            playing_low = low;
        }
        if Instant::now() >= next_note {
            let lines = receiver.lines();
            let now: u64 = lines
                .iter()
                .filter_map(|(tx, _)| receiver.playout(tx))
                .map(|p| p.concealed)
                .sum();
            if now != covered {
                let lines: Vec<String> = lines.iter().map(|(tx, l)| format!("{tx}: {l}")).collect();
                info(&format!("routed audio {name:?}: {}", lines.join("; ")));
                covered = now;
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
            engine.out.card_fault(1);
            engine.out.begin_anew();
        }
        mix.fill(0.0);
        let due = t0 + Duration::from_micros(n * 10_000);
        let late_ns = Instant::now().saturating_duration_since(due).as_nanos() as i64;
        let (now, clock) = timed::now();
        engine.add_at(&mut mix, ch, late_ns, now, clock);
        for (i, frame) in mix.chunks_exact(ch).enumerate() {
            for (c, v) in frame.iter().enumerate() {
                planar[c][i] = *v;
            }
        }
        engine.last.process(&mut planar);
        sink(&AudioFrame {
            sample_rate: RATE,
            timestamp_ns: ns0 + n * 10_000_000,
            channels: &planar[..],
        });
        n += 1;
    }
    info(&format!("routed audio {name:?}: stopped"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_sound::time::Account;

    const MS: i64 = 1_000_000;
    const SITE: Clock = Clock::Site(0x51DE);

    #[test]
    fn the_site_s_delay_wins_and_low_latency_takes_no_margin() {
        assert_eq!(delay_mode(None, false), DelayMode::Auto);
        assert_eq!(delay_mode(None, true), DelayMode::Lowest);
        assert_eq!(delay_mode(Some(80), true), DelayMode::Set(80));
        assert_eq!(delay_mode(Some(5), false), DelayMode::Set(LEAST_MS));
    }

    /// In pretend time: a transmitter's click each second reaches the host at the delay
    /// that is set, by the time the host's block is for, although the pump wakes late by
    /// up to 2 ms, another amount each time; and two loud transmitters together stay under
    /// the last stage's ceiling.
    #[test]
    fn a_click_is_heard_at_the_delay_set() {
        const START_S: i64 = 1_000;
        let start = Ns::from(START_S) * 1_000_000_000;
        let (receiver, mut engine) = Timed::new(2);
        let mut planar = vec![vec![0f32; BLOCK]; 2];
        let mut heard = Vec::new();
        for n in 0..600i64 {
            // The block of the 10 ms before, come 2 ms after its end.
            let late = [0, 2, 1, 2][(n % 4) as usize] * MS;
            let due = start + Ns::from(n * 10 * MS);
            if n > 0 {
                let first = START_S * i64::from(RATE) + (n - 1) * BLOCK as i64;
                let row: Vec<f32> = (0..BLOCK as i64)
                    .map(|i| {
                        let click = (first + i) % i64::from(RATE) == 0;
                        if click { 0.8 } else { 0.0 }
                    })
                    .collect();
                let account = Account::taken(first, RATE, SITE);
                for source in ["A (Mic)", "B (Mic)"] {
                    let arrival = Arrival {
                        source,
                        account: &account,
                        trip: None,
                        channels: std::slice::from_ref(&row),
                        numbers: None,
                        map: &[(0, 1)],
                        mode: DelayMode::Set(40),
                    };
                    receiver.arrived_at(&arrival, due, SITE);
                }
            }
            let mut mix = vec![0f32; BLOCK * 2];
            engine.add_at(&mut mix, 2, late, due + Ns::from(late), SITE);
            for (i, f) in mix.as_chunks::<2>().0.iter().enumerate() {
                (planar[0][i], planar[1][i]) = (f[0], f[1]);
            }
            engine.last.process(&mut planar);
            assert!(planar[0].iter().all(|x| *x == 0.0), "not routed there");
            for (i, x) in planar[1].iter().enumerate() {
                assert!(x.abs() <= 0.9, "{x} left the last stage");
                if *x > 0.5 {
                    let at = n * 10 * MS + HEARD_NS + i as i64 * 1_000 * MS / i64::from(RATE);
                    heard.push(at);
                }
            }
        }
        // (The first second is the one in which the pump's calls are learned.)
        for second in 2..5 {
            let want = second * 1_000 * MS + 40 * MS;
            let near = heard.iter().map(|at| (at - want).abs()).min();
            assert!(near.is_some_and(|off| off <= MS), "{near:?} off");
        }
    }
}
