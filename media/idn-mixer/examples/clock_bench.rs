//! The desk's clock under control work: how late its blocks start, and what the process
//! costs, while the things an operator's surface does go on beside it. A busy desk of 32
//! channels is fed sound and run for a stretch per case:
//!
//! - at rest;
//! - a fader stepped 100 times a second;
//! - recording all channels;
//! - recording, a fader stepped 100 times a second (each step is written as a move);
//! - recording with 2000 markers, the state read 20 times a second;
//! - an offline desk playing that recording with its moves.
//!
//! Per case: blocks skipped, the worst late start, times behind, a block's processing time,
//! the process's CPU, and how long the calls made took. No plugins, no network.
//!
//!   cargo run --release -p idn-mixer --example clock_bench [-- SECONDS_PER_CASE]

use idn_mixer::engine::OfflineConfig;
use idn_mixer::record::Transport;
use idn_mixer::record::markers::MarkerFields;
use idn_mixer::{Console, ConsoleConfig};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const CHANNELS: usize = 32;
const RATE: u32 = 48_000;

/// The process's CPU time so far, seconds (user and system).
fn cpu_s() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // (After the program's name, which may hold spaces: fields 14 and 15 of the line.)
    let rest = stat.rsplit(')').next().unwrap_or("");
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    (ticks(11) + ticks(12)) / 100.0
}

/// The calls a case made: how many, their mean and their longest, ms.
#[derive(Default)]
struct Calls {
    n: u64,
    total: Duration,
    worst: Duration,
}

impl Calls {
    fn time<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let out = f();
        let took = t.elapsed();
        self.n += 1;
        self.total += took;
        self.worst = self.worst.max(took);
        out
    }

    fn text(&self) -> String {
        if self.n == 0 {
            return "-".into();
        }
        format!(
            "{} calls, mean {:.3} ms, longest {:.2} ms",
            self.n,
            self.total.as_secs_f64() * 1000.0 / self.n as f64,
            self.worst.as_secs_f64() * 1000.0
        )
    }
}

/// Runs `work` every `every` for `secs` on desk `c`, and prints what the clock did
/// meanwhile.
fn case(
    c: &Console,
    name: &str,
    secs: f64,
    every: Duration,
    mut work: impl FnMut(&mut Calls, u64),
) {
    let before = c.state();
    let (cpu0, t0) = (cpu_s(), Instant::now());
    let mut calls = Calls::default();
    let mut k = 0u64;
    while t0.elapsed().as_secs_f64() < secs {
        work(&mut calls, k);
        k += 1;
        std::thread::sleep(every);
    }
    let (wall, cpu) = (t0.elapsed().as_secs_f64(), cpu_s() - cpu0);
    let after = c.state();
    let n = |v: &Value, k: &str| v[k].as_f64().unwrap_or(0.0);
    let behind = |v: &Value| v["behind"]["count"].as_f64().unwrap_or(0.0);
    println!(
        "{name:<44} skipped {:>4}  behind {:>3}  worst late start {:>6.2} ms  block {:>5.3} ms  cpu {:>5.1}%  | {}",
        n(&after, "late_blocks") - n(&before, "late_blocks"),
        behind(&after) - behind(&before),
        n(&after, "start_late_ms_worst_10s"),
        n(&after, "block_ms"),
        100.0 * cpu / wall,
        calls.text()
    );
}

/// Every channel with its gate, EQ, compressor and sends on.
fn busy(c: &Console) {
    for n in 1..=CHANNELS {
        c.channel(
            n,
            &json!({"hpf": 80.0, "gate": {"on": true}, "eq_on": true, "comp": {"on": true}}),
        )
        .unwrap();
    }
}

/// Feeds every desk input a tone until `stop`.
fn feeder(c: Arc<Console>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let block: Vec<f32> = (0..480).map(|k| 0.2 * (k as f32 * 0.13).sin()).collect();
        let all = vec![block; CHANNELS];
        let mut due = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let _ = c.feed("bench", 1, RATE, &all);
            due += Duration::from_millis(10);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
    })
}

fn main() {
    let secs: f64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(25.0);
    let dir = std::env::temp_dir().join(format!("idn-clock-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let c = Arc::new(
        Console::start(ConsoleConfig {
            name: "Clock bench".into(),
            channels: CHANNELS,
            inputs: CHANNELS,
            mdns: Some(false),
            recordings: Some(dir.join("recordings")),
            ..Default::default()
        })
        .unwrap(),
    );
    busy(&c);
    let stop = Arc::new(AtomicBool::new(false));
    let feed = feeder(c.clone(), stop.clone());
    std::thread::sleep(Duration::from_secs(3));
    let st = c.state();
    println!(
        "{CHANNELS} channels, block {} at {} Hz, real-time clock: {}; {secs} s per case",
        st["block"], st["rate"], st["clock_realtime"]
    );

    let ten_ms = Duration::from_millis(10);
    let step = |c: &Console, calls: &mut Calls, k: u64| {
        let db = -20.0 + (k % 200) as f32 * 0.1;
        calls.time(|| c.set_fader(1 + (k as usize / 200) % CHANNELS, db).unwrap());
    };
    case(&c, "at rest", secs, ten_ms, |_, _| ());
    case(&c, "a fader stepped 100/s", secs, ten_ms, |calls, k| {
        step(&c, calls, k)
    });
    let name = c.record_start(None, Some("Bench")).unwrap();
    case(&c, "recording", secs, ten_ms, |_, _| ());
    case(
        &c,
        "recording, a fader stepped 100/s",
        secs,
        ten_ms,
        |calls, k| step(&c, calls, k),
    );
    println!("moves written: {}", c.moves_state());
    let mut placing = Calls::default();
    for k in 0..2000 {
        let fields = MarkerFields {
            name: Some(format!("Marker {k}")),
            ..Default::default()
        };
        if let Err(e) = placing.time(|| c.record_marker(fields, None, None)) {
            println!("markers: stopped at {k}: {e}");
            break;
        }
    }
    println!("2000 markers placed: {}", placing.text());
    case(
        &c,
        "recording, 2000 markers, state read 20/s",
        secs,
        Duration::from_millis(50),
        |calls, _| {
            calls.time(|| c.state());
        },
    );
    c.record_stop().unwrap();
    stop.store(true, Ordering::Relaxed);
    feed.join().unwrap();
    drop(c);

    // The offline desk on that recording, its moves played.
    let off = Console::start_offline(OfflineConfig {
        recording: dir.join("recordings").join(&name),
        ..Default::default()
    })
    .unwrap();
    off.soundcheck_transport(Transport::Loop(true)).unwrap();
    off.soundcheck_transport(Transport::Play).unwrap();
    println!("offline desk: moves {}", off.moves_state());
    case(
        &off,
        "offline desk playing the moves",
        secs,
        ten_ms,
        |_, _| (),
    );
    case(
        &off,
        "offline desk, moves, state read 20/s",
        secs,
        Duration::from_millis(50),
        |calls, _| {
            calls.time(|| off.state());
        },
    );
    println!("offline desk: moves {}", off.moves_state());
    drop(off);
    let _ = std::fs::remove_dir_all(&dir);
}
