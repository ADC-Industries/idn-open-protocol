//! The desk's processing time per block: a busy 32-channel desk (gate, EQ, compressor,
//! de-esser, sends to aux, FX and groups on every channel; bus dynamics), the default
//! desk, and the busy desk on near-silence (denormals). No plugins, no network.
//!
//! Also the heap allocations made per block on the desk's thread (the clock thread must
//! not wait on the allocator), and the clock thread's whole block: the desk, then its
//! outputs handed to the network (`send_audio`), as the engine does.
//!
//! Each block waits for its due time as the desk's clock thread does, at the priority that
//! thread asks for, so the blocks run as in a desk. `--flat` runs them one after another
//! without a pause, at the priority the program was started with; a real-time thread that
//! never sleeps has its processor taken back by the system now and then, which then shows
//! as a "worst" block that is none of the desk's work.
//!
//! The table is said in [`HELP`] (`--help`).
//!
//!   [IDN_DESK_BLOCK=32|64|128|256] cargo run --release -p idn-mixer --example desk_bench [-- [--flat] [--late-us N] [SECONDS]]

use idn_audio::timed_desk::{DeskCards, DeskSide};
use idn_mixer::desk::{Desk, SendTo, default_block};

/// The block the desks here are made with: the machine's default (`IDN_DESK_BLOCK`, else
/// 128), so the buffers match the desk (`IDN_DESK_BLOCK=32 desk_bench`).
fn bs() -> usize {
    default_block()
}
use idn_open_protocol::ptp::mono_ns;
use idn_sound_bench::blocks::{Block, RunWaits, Summary, Tally};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const IO: usize = 64;
const HZ: u32 = 48_000;

const HELP: &str = "\
desk_bench [--flat] [--late-us N] [SECONDS]

The desk's processing time per block, for a list of desks. The block is the machine's
default (IDN_DESK_BLOCK=32|64|128|256, else 128), at 48 kHz.

  SECONDS      sound per case (default 30). The blocks run in real time, so this is also
               how long a case takes; the whole list takes about 13 times as long
  --flat       run the blocks one after another without a pause, and ask for no priority
  --late-us N  count a wake as late when it is more than N us late (default 50)

By default each block waits for its due time as the desk's clock thread does, at the
priority that thread asks for (whether it was granted is printed).

Lines that begin with # are remarks. The rest is a table: a line of column names, then a
line per case, separated by spaces; the last column, the case's name, may hold spaces.
Times are in microseconds; n/a: not known on this system or in this mode.

  mean_us       a block's time from start to end, the mean
  cpu_pct       the mean as a share of the block's budget (its length), percent
  p99_us        99 of 100 blocks took no longer
  worst_us      the longest block
  worst_own_us  that block without the time its thread was ready but not run (Linux)
  wait_max_us   the longest the thread was ready but not run, within one block or
                between two of them (Linux)
  over_budget   how many blocks took longer than their budget
  late_wakes    how many blocks were woken more than --late-us after they were due (after
                the thread began to wait, for one that began past its due time)
  late_max_us   the latest wake
  allocs        memory allocations per block on the desk's thread
  case          the desk
";

/// Counts allocations made on a thread while its `COUNTING` is on.
struct Counting;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static TRACE: Cell<bool> = const { Cell::new(false) };
}
// SAFETY: every block comes from and goes back to System with the caller's layout; the
// counting and tracing don't panic.
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
        if COUNTING.with(Cell::get) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            // `IDN_BENCH_TRACE=1`: where the first one comes from (once).
            if TRACE.with(Cell::get) {
                TRACE.with(|t| t.set(false));
                COUNTING.with(|c| c.set(false));
                // Not `eprintln!`: an allocator must not panic (a failed write is ignored).
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "{}",
                    std::backtrace::Backtrace::force_capture()
                );
                COUNTING.with(|c| c.set(true));
            }
        }
        // SAFETY: the caller's layout, passed on to System.
        unsafe { std::alloc::System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
        // SAFETY: `p` came from System (every allocation here does) with layout `l`.
        unsafe { std::alloc::System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, n: usize) -> *mut u8 {
        if COUNTING.with(Cell::get) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: `p` came from System (every allocation here does) with layout `l`.
        unsafe { std::alloc::System.realloc(p, l, n) }
    }
}
#[global_allocator]
static A: Counting = Counting;

fn busy(d: &mut Desk) {
    let mut s = d.settings().clone();
    for (i, c) in s.channels.iter_mut().enumerate() {
        c.shown = Some(true);
        c.hpf = 80.0;
        c.gate.on = true;
        c.eq_on = true;
        for b in &mut c.eq {
            b.on = true;
            b.gain = 3.0;
        }
        c.comp.on = true;
        c.deesser.on = i % 2 == 0;
        for k in 0..4 {
            c.sends[k] = SendTo {
                on: true,
                level: -6.0,
                ..Default::default()
            };
        }
        c.fx_sends[i % 2] = SendTo {
            on: true,
            level: -10.0,
            ..Default::default()
        };
        c.groups[i % 4] = true;
    }
    for b in [&mut s.main].into_iter().chain(s.aux.iter_mut()) {
        b.comp.on = true;
        b.limiter.on = true;
    }
    for g in s.groups.iter_mut().take(4) {
        g.comp.on = true;
        g.to_main = true;
    }
    for f in s.fx.iter_mut() {
        f.to_main = true;
    }
    d.set(s, false);
}

/// [`busy`] with the step 9 processing on every channel (§M.28): the gate a ducker keyed
/// from channel 1 through key filters, with hold; the compressor parallel (50 %), RMS,
/// auto release, its key high-passed; 24 dB filters both ways; sends tapped at the
/// input, before and after the EQ.
fn busy_new(d: &mut Desk) {
    busy(d);
    let mut s = d.settings().clone();
    for (i, c) in s.channels.iter_mut().enumerate() {
        c.lpf = 16_000.0;
        (c.hpf_slope, c.lpf_slope) = (24, 24);
        c.gate.mode = idn_mixer::desk::GateMode::Ducker;
        c.gate.key = if i == 0 { 0 } else { 1 };
        (c.gate.key_hpf, c.gate.key_lpf, c.gate.hold) = (200.0, 5000.0, 50.0);
        c.comp.mix = 50.0;
        c.comp.detect = idn_mixer::desk::Detect::Rms;
        c.comp.auto_release = true;
        c.comp.key_hpf = 100.0;
        use idn_mixer::desk::SendTap;
        for (k, t) in [SendTap::Input, SendTap::PreEq, SendTap::PostEq]
            .iter()
            .enumerate()
        {
            c.sends[k].tap = Some(*t);
        }
    }
    d.set(s, false);
}

/// [`busy`] with what came after it: every bus's loudness metered (BS.1770, as the main
/// mix's) and each FX return sent into four aux buses.
fn busy_loud(d: &mut Desk) {
    busy(d);
    let mut s = d.settings().clone();
    for b in s
        .aux
        .iter_mut()
        .chain(s.groups.iter_mut())
        .chain(s.matrix.iter_mut())
        .chain(s.fx.iter_mut())
    {
        b.loudness = true;
    }
    for f in s.fx.iter_mut() {
        for k in 0..4 {
            f.aux_sends[k] = SendTo {
                on: true,
                level: -10.0,
                ..Default::default()
            };
        }
    }
    d.set(s, false);
}

/// How the blocks are run.
#[derive(Clone, Copy)]
struct Run {
    /// One after another without a pause, not each at its due time.
    flat: bool,
    /// A wake later than this is counted, ns.
    late_over: u64,
}

/// A block's length, ns.
fn period() -> u64 {
    bs() as u64 * 1_000_000_000 / u64::from(HZ)
}

/// The blocks' due times, waited for as the desk's clock thread does (`run` in
/// `engine/workers/clock.rs`): with its own wait, on a desk without cards.
struct Paced {
    side: DeskSide,
    /// The next block.
    k: u64,
    /// Never set.
    stop: AtomicBool,
}

impl Paced {
    fn new() -> Paced {
        Paced {
            side: DeskCards::new(HZ, bs(), IO).desk_side(),
            k: 0,
            stop: AtomicBool::new(false),
        }
    }

    /// Waits for the next block; gives how late the thread was woken for it, ns: after the
    /// block was due, or after the wait began where that was past the due time already (the
    /// block before took too long, which is counted as that block's).
    fn wait(&mut self) -> u64 {
        /// Further behind than this the clock leaves blocks out rather than rush.
        const FAR_BEHIND: i64 = 50_000_000;
        let mut late = 0;
        loop {
            let asked = mono_ns();
            let block = self.side.wait(self.k, &self.stop);
            let due = block.expect("nothing stops the wait").due_mono;
            // (The clock's thread blocks for a moment in each block, however late it is:
            // the system stops a real-time thread that never does.)
            std::thread::sleep(Duration::from_micros(1));
            let now = mono_ns();
            late = late.max((now - due.max(asked)).max(0) as u64);
            if now - due <= FAR_BEHIND {
                self.k += 1;
                return late;
            }
            self.k += (now - due) as u64 / period();
        }
    }
}

/// Runs `blocks` blocks (each also sent, as the clock does, with `out`); gives their times
/// and allocations per block.
fn time(
    d: &mut Desk,
    blocks: usize,
    amp: f32,
    out_to: Option<&std::sync::Arc<idn_open_protocol::api::Output>>,
    run: Run,
) -> (Summary, f64) {
    // As the engine: the outputs handed to an output thread, which sends them and hands
    // back buffers for the next block.
    let (to_out, from_clock) = std::sync::mpsc::sync_channel::<Vec<Vec<f32>>>(8);
    let (to_clock, spare) = std::sync::mpsc::sync_channel::<Vec<Vec<f32>>>(8);
    for _ in 0..4 {
        let _ = to_clock.try_send(vec![vec![0.0; bs()]; IO]);
    }
    if let Some(o) = out_to.cloned() {
        std::thread::spawn(move || {
            while let Ok(block) = from_clock.recv() {
                let _ = to_clock.try_send(vec![vec![0.0; bs()]; block.len()]);
                let _ = o.send_audio(
                    idn_open_protocol::api::AudioBlock::new(48_000, block),
                    idn_open_protocol::api::AudioOptions::default(),
                );
            }
        });
    }
    let mut seed = 1u32;
    let mut noise = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
    };
    let mut out = vec![vec![0.0; bs()]; IO];
    let mut input = vec![vec![0.0; bs()]; IO];
    let mut tally = Tally::new(blocks, period(), run.late_over);
    // The thread's waits to be run: read outside a block's time.
    let waits = RunWaits::of_this_thread();
    let waited = || waits.as_ref().and_then(RunWaits::total_ns);
    let since = |now: Option<u64>, then: Option<u64>| Some(now?.saturating_sub(then?));
    let mut waited_at_end = waited();
    let mut paced = (!run.flat).then(Paced::new);
    let mut allocs = 0u64;
    // The first blocks of a fresh desk fault its memory in: not counted.
    let warm = 100;
    for b in 0..blocks + warm {
        if b == warm + 1 && std::env::var("IDN_BENCH_TRACE").as_deref() == Ok("1") {
            TRACE.with(|t| t.set(true));
        }
        for (k, ch) in input.iter_mut().enumerate() {
            for (i, v) in ch.iter_mut().enumerate() {
                let tone =
                    (2.0 * std::f32::consts::PI * 110.0 * (k + 1) as f32 * (b * bs() + i) as f32
                        / 48_000.0)
                        .sin();
                *v = amp * (0.7 * tone + 0.3 * noise());
            }
        }
        // (The input is made before the wait: it is no work of the desk's.)
        let woke_late = paced.as_mut().map(Paced::wait);
        let waited_at_start = waited();
        let start = Instant::now();
        let a0 = ALLOCS.load(Ordering::Relaxed);
        COUNTING.with(|c| c.set(true));
        d.process(&input, &mut out);
        if out_to.is_some() {
            let next = spare
                .try_recv()
                .unwrap_or_else(|_| vec![vec![0.0; bs()]; IO]);
            let _ = to_out.try_send(std::mem::replace(&mut out, next));
        }
        COUNTING.with(|c| c.set(false));
        let took = start.elapsed().as_nanos() as u64;
        let waited_before = since(waited_at_start, waited_at_end);
        waited_at_end = waited();
        if b >= warm {
            allocs += ALLOCS.load(Ordering::Relaxed) - a0;
            tally.add(Block {
                took,
                waited: since(waited_at_end, waited_at_start),
                waited_before,
                woke_late,
            });
        }
    }
    let summary = tally.summary().expect("at least one block");
    (summary, allocs as f64 / blocks as f64)
}

/// The table's line of column names ([`HELP`] says what each is).
fn print_columns() {
    println!(
        "{:>8} {:>7} {:>8} {:>9} {:>12} {:>11} {:>11} {:>10} {:>11} {:>7}  case",
        "mean_us",
        "cpu_pct",
        "p99_us",
        "worst_us",
        "worst_own_us",
        "wait_max_us",
        "over_budget",
        "late_wakes",
        "late_max_us",
        "allocs"
    );
}

/// A case's line of the table.
fn print_case(name: &str, (s, allocs): (Summary, f64)) {
    let us = |ns: Option<u64>| {
        ns.map_or_else(
            || "n/a".to_owned(),
            |ns| format!("{:.1}", ns as f64 / 1000.0),
        )
    };
    println!(
        "{:>8.1} {:>7.1} {:>8} {:>9} {:>12} {:>11} {:>11} {:>10} {:>11} {allocs:>7.1}  {name}",
        s.mean / 1000.0,
        s.mean / period() as f64 * 100.0,
        us(Some(s.p99)),
        us(Some(s.worst)),
        us(s.worst_own),
        us(s.wait_max),
        s.over_budget,
        s.late
            .map_or_else(|| "n/a".to_owned(), |l| l.count.to_string()),
        us(s.late.map(|l| l.max)),
    );
    // (Through RealtimeKit only: see `idn_common::rt::limit_reached`.)
    if idn_common::rt::limit_reached() {
        println!(
            "# real-time priority: lost in the case above (worked too long without a pause); \
             normal priority from there on"
        );
    }
}

/// What the command line asks for: the seconds a case and how to run it. `None`: the help.
fn arguments() -> Result<Option<(f64, Run)>, String> {
    let mut secs = 30.0;
    let mut late_us = 50u64;
    let mut flat = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--help" | "-h" => return Ok(None),
            "--flat" => flat = true,
            "--late-us" => {
                late_us = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or("--late-us wants a whole number of microseconds")?;
            }
            _ => {
                secs = a
                    .parse()
                    .ok()
                    .filter(|s: &f64| s.is_finite() && *s > 0.0)
                    .ok_or_else(|| format!("not an option or a number of seconds: {a}"))?;
            }
        }
    }
    let late_over = late_us.saturating_mul(1000);
    Ok(Some((secs, Run { flat, late_over })))
}

fn main() {
    let (secs, run) = match arguments() {
        Ok(Some(asked)) => asked,
        Ok(None) => {
            print!("{HELP}");
            return;
        }
        Err(e) => {
            eprintln!("desk_bench: {e} (--help says more)");
            std::process::exit(2);
        }
    };
    // (Ten at least: some cases run a tenth of them first.)
    let blocks = ((secs * f64::from(HZ) / bs() as f64) as usize).max(10);
    // As the desk's clock thread runs (`IDN_BENCH_NO_FTZ=1`: without).
    if std::env::var("IDN_BENCH_NO_FTZ").as_deref() != Ok("1") {
        idn_common::rt::flush_denormals();
    }
    let publisher =
        idn_open_protocol::api::Publisher::new(idn_open_protocol::api::PublisherConfig {
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
    let output = std::sync::Arc::new(
        idn_open_protocol::api::Output::new(
            &publisher,
            idn_open_protocol::api::OutputConfig::new("Desk bench"),
        )
        .unwrap(),
    );
    println!(
        "# {blocks} blocks of {} samples a case, {:.1} us each",
        bs(),
        period() as f64 / 1000.0
    );
    if run.flat {
        println!("# flat out: no wait between blocks; real-time priority: not asked for");
    } else {
        // Asked for as the desk's clock thread does.
        let got = idn_common::rt::audio_this_thread();
        println!(
            "# each block at its due time; real-time priority: {}",
            if got { "granted" } else { "refused" }
        );
        println!(
            "# late_wakes: more than {} us late",
            run.late_over as f64 / 1000.0
        );
    }
    print_columns();
    for channels in [32, 64] {
        let mut d = Desk::with_io(channels, IO, IO);
        busy(&mut d);
        print_case(
            &format!("{channels} ch busy, −20 dBFS"),
            time(&mut d, blocks, 0.1, None, run),
        );
        // Banks of four at rest (§M.24): three quarters of the channels muted.
        let mut d = Desk::with_io(channels, IO, IO);
        busy(&mut d);
        let mut s = d.settings().clone();
        for c in s.channels.iter_mut().skip(channels / 4) {
            c.mute = true;
        }
        d.set(s, false);
        let _ = time(&mut d, blocks / 10, 0.1, None, run);
        print_case(
            &format!("{channels} ch busy, 3/4 muted"),
            time(&mut d, blocks, 0.1, None, run),
        );
        let mut d = Desk::with_io(channels, IO, IO);
        print_case(
            &format!("{channels} ch default desk"),
            time(&mut d, blocks, 0.1, None, run),
        );
        let mut d = Desk::with_io(channels, IO, IO);
        busy(&mut d);
        let _ = time(&mut d, blocks / 10, 0.1, None, run);
        print_case(
            &format!("{channels} ch busy, near-silence"),
            time(&mut d, blocks, 1e-30, None, run),
        );
        let mut d = Desk::with_io(channels, IO, IO);
        busy_new(&mut d);
        print_case(
            &format!("{channels} ch busy + §M.28"),
            time(&mut d, blocks, 0.1, None, run),
        );
        let mut d = Desk::with_io(channels, IO, IO);
        busy(&mut d);
        print_case(
            &format!("{channels} ch busy + send"),
            time(&mut d, blocks, 0.1, Some(&output), run),
        );
        // `IDN_DESK_BENCH_NEW=1`: the busy desk with every bus's loudness and FX into aux.
        if std::env::var("IDN_DESK_BENCH_NEW").as_deref() == Ok("1") {
            let mut d = Desk::with_io(channels, IO, IO);
            busy_loud(&mut d);
            print_case(
                &format!("{channels} ch busy, loudness, fx→aux"),
                time(&mut d, blocks, 0.1, None, run),
            );
        }
    }
}
