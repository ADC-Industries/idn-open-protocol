//! What the desk does to its sound today: its delay against the delay it states, the
//! line-up of its channels, its steps when something changes, and its quality.
//!
//! The desk runs alone on this machine, in real time: no sound card, no Node, nothing
//! announced on the network. Test sounds go in by `Console::feed` and the desk's outputs
//! come back by a tap on its output.
//!
//!   cargo run --release -p idn-mixer --example baseline_desk
//!   [-- --seconds N] [--case delay|lineup|stages|steps|quality]
//!
//! **The two ends of every delay here.** Sound goes in when a block is handed to
//! `feed()`: the block's first sample counts as handed over at the block's planned
//! moment, and each later sample 1/48000 s after the one before it. Sound comes out at the
//! moment the desk's block that holds it was due (the time the desk stamps on it), again
//! 1/48000 s a sample. The tap hands that block out a little later, once the desk has
//! worked: that is measured apart, on the machine's clock ("due → handed out by the tap").
//! So no buffer of a sound card is in any figure: neither that of a card the sound would
//! come from, nor that of the card it would play on.
//!
//! The two grids of blocks are not in step, so a delay is right to half a sample, and
//! where the grids happen to lie is different in every run. A click between two samples
//! counts at the higher of them, so a steady delay may still move by a sample.
//!
//! All cases with 10 s each take about five minutes.

use idn_mixer::desk::{BLOCKS, Desk, OUTPUTS};
use idn_mixer::iem::IemConfig;
use idn_mixer::{Console, ConsoleConfig};
use idn_open_protocol::api::{TappedFrame, timestamp_at};
use idn_open_protocol::ptp::mono_ns;
use idn_sound_bench::measure::delay::{ClickDelays, Delay, delay, delays_of_clicks, line_up};
use idn_sound_bench::measure::level::{clips, db, from_db, peak};
use idn_sound_bench::measure::spectrum::{ToneQuality, tone_quality};
use idn_sound_bench::measure::steps::{fade_shape, tone_faults};
use idn_sound_bench::rng::Rng;
use idn_sound_bench::signal;
use serde_json::{Value, json};
use std::f64::consts::{FRAC_PI_2, TAU};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

type Res<T> = Result<T, String>;

const HZ: u32 = 48_000;
const RATE: f64 = HZ as f64;
/// The same as a count of samples in a second.
const SECOND: usize = HZ as usize;
/// Channels on the desk. Its inputs, buses and outputs are as many as it has by default.
const CHANNELS: usize = 8;
/// The desk's block where the case is not about blocks: its built-in default.
const BLOCK: usize = 128;
/// Time for a feed to find its delay. It sets that in the first seconds.
const SETTLE_S: usize = 8;

/// The desk outputs watched: main left, main right, and desk inputs 1 and 2 as the desk
/// took them for the same block (patched to outputs 3 and 4).
const LEFT: usize = 0;
const RIGHT: usize = 1;
const INPUT_1: usize = 2;
const INPUT_2: usize = 3;
const WATCHED: usize = 4;

/// Clicks of one sample, this high, this far apart. They are further apart than any delay
/// looked for.
const CLICK: f32 = 0.5;
const CLICK_EVERY: usize = 12_000;
const CLICK_HEARD: f32 = 0.1;
const FARTHEST: i64 = 9_000;

const CASES: [&str; 5] = ["delay", "lineup", "stages", "steps", "quality"];

fn main() -> Res<()> {
    let (seconds, case) = arguments()?;
    let span = Span {
        settle: SETTLE_S * SECOND,
        measure: seconds * SECOND,
    };
    println!(
        "The desk alone, in real time: {CHANNELS} channels, {HZ} Hz, {seconds} s a figure \
         after {SETTLE_S} s to settle.\n\
         All figures depend on this machine's load while they were taken.\n\
         In: handed to feed(). Out: due from the desk's clock. No sound card's buffer is \
         in any figure.\n\
         smp: samples at {HZ} Hz. Three figures a / b / c: smallest, mean, largest."
    );
    let mut table = Table::default();
    let wanted = |name: &str| case.as_deref().is_none_or(|c| c == name);
    if wanted("delay") {
        delays(&mut table, span)?;
    }
    if wanted("lineup") {
        lineup(&mut table, span)?;
    }
    if wanted("stages") {
        stages(&mut table, span)?;
    }
    if wanted("steps") {
        steps(&mut table, span)?;
    }
    if wanted("quality") {
        quality(&mut table, span)?;
    }
    table.print();
    Ok(())
}

fn arguments() -> Res<(usize, Option<String>)> {
    let (mut seconds, mut case) = (10, None);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let value = args.next().ok_or(format!("{a}: a value is missing"))?;
        match a.as_str() {
            "--seconds" => {
                seconds = value
                    .parse::<usize>()
                    .ok()
                    .filter(|s| (2..=600).contains(s))
                    .ok_or("--seconds: 2 to 600")?;
            }
            "--case" if CASES.contains(&value.as_str()) => case = Some(value),
            "--case" => return Err(format!("--case: one of {}", CASES.join(", "))),
            _ => return Err(format!("{a}: only --seconds N and --case NAME")),
        }
    }
    Ok((seconds, case))
}

// ---- The run: sound in by feed(), sound out by the tap ----

/// A run's parts, in samples of the sound fed.
#[derive(Clone, Copy)]
struct Span {
    settle: usize,
    measure: usize,
}

impl Span {
    fn end(self) -> usize {
        self.settle + self.measure
    }

    /// Half a second more is fed, so that what was fed last is still heard.
    fn total(self) -> usize {
        self.end() + SECOND / 2
    }
}

/// Where a moment of the machine's clock lies in the sound fed. Sample 0 is handed to the
/// desk at `base`.
#[derive(Clone, Copy)]
struct Timeline {
    base: i64,
}

impl Timeline {
    fn position(self, mono: i64) -> f64 {
        (mono - self.base) as f64 * RATE / 1e9
    }

    fn moment(self, position: usize) -> i64 {
        self.base + (position as f64 * 1e9 / RATE).round() as i64
    }

    /// Waits for the moment of a position. Gives how late it woke, in ns.
    fn wait(self, position: usize) -> i64 {
        let at = self.moment(position);
        let left = at - mono_ns();
        if left > 0 {
            std::thread::sleep(Duration::from_nanos(left as u64));
        }
        mono_ns() - at
    }
}

/// How late something came, over many times.
#[derive(Clone, Copy, Default)]
struct Lateness {
    sum: f64,
    most: i64,
    count: usize,
}

impl Lateness {
    fn add(&mut self, ns: i64) {
        self.sum += ns as f64;
        self.most = self.most.max(ns);
        self.count += 1;
    }

    fn text(self) -> String {
        format!(
            "mean {:.3} ms, most {:.3} ms",
            self.sum / self.count.max(1) as f64 / 1e6,
            self.most as f64 / 1e6
        )
    }
}

/// One program's sound for the desk: each is played by a delay of its own in the desk.
struct Feed {
    name: &'static str,
    /// The desk input its first channel lands on, from 1.
    first: usize,
    channels: Vec<Vec<f32>>,
}

/// What the tap was handed. It runs on the desk's output thread, so it only copies.
#[derive(Default)]
struct Taken {
    /// When each block was due, on the machine's clock.
    due: Vec<i64>,
    late: Lateness,
    sound: [Vec<f32>; WATCHED],
    block: usize,
}

impl Taken {
    fn with_room(block: usize, samples: usize) -> Taken {
        Taken {
            due: Vec::with_capacity(samples / block),
            sound: std::array::from_fn(|_| Vec::with_capacity(samples)),
            block,
            ..Taken::default()
        }
    }

    fn take(&mut self, f: &TappedFrame) {
        if f.audio.len() < WATCHED || f.audio.iter().any(|c| c.len() != self.block) {
            return;
        }
        let now = mono_ns();
        // The stamp is the block's due moment, in units of 100 ns since 1970. Taken back
        // to the machine's clock by how long ago it is.
        let due = now - (timestamp_at(now) - f.timestamp) * 100;
        self.due.push(due);
        self.late.add(now - due);
        for (kept, heard) in self.sound.iter_mut().zip(&f.audio) {
            kept.extend_from_slice(heard);
        }
    }

    /// The blocks laid on the time line of the sound fed.
    fn lay(self, line: Timeline, span: Span) -> Res<Heard> {
        let block = self.block as f64;
        let at: Vec<f64> = self.due.iter().map(|&d| line.position(d)).collect();
        let first = at
            .iter()
            .position(|&p| p >= span.settle as f64)
            .ok_or("the desk handed out no sound")?;
        // Blocks are a whole number of blocks apart. A stamp is a few µs off now and
        // then, so the place of the whole grid is the middle of what all of them say.
        let turns: Vec<i64> = at
            .iter()
            .map(|p| ((p - at[first]) / block).round() as i64)
            .collect();
        let mut starts: Vec<f64> = at[first..]
            .iter()
            .zip(&turns[first..])
            .map(|(p, &n)| p - n as f64 * block)
            .collect();
        starts.sort_by(f64::total_cmp);
        let start = starts[starts.len() / 2];
        let off_grid = starts.iter().filter(|&&s| (s - start).abs() > 1.0).count();
        let expected = turns.last().copied().unwrap_or(0) + 1;
        let missing = expected - (turns.len() - first) as i64;
        let start = start.round() as i64;
        let sound = self.sound.map(|taken| {
            let mut whole = signal::silence(span.total());
            for (part, n) in taken.chunks(self.block).zip(&turns) {
                let from = start + n * self.block as i64;
                for (i, &x) in part.iter().enumerate() {
                    let to = usize::try_from(from + i as i64).ok();
                    if let Some(place) = to.and_then(|to| whole.get_mut(to)) {
                        *place = x;
                    }
                }
            }
            whole
        });
        Ok(Heard {
            sound,
            late: self.late,
            missing,
            off_grid,
        })
    }
}

/// The desk's outputs on the time line of the sound fed: sample `i` came out as many
/// samples after the start as sample `i` of the sound fed went in.
struct Heard {
    sound: [Vec<f32>; WATCHED],
    /// From a block's due moment to the tap's call.
    late: Lateness,
    /// Blocks the desk skipped or did not hand out.
    missing: i64,
    /// Blocks whose stamp is not on the grid of the others.
    off_grid: usize,
}

struct Run<T> {
    heard: Heard,
    /// From a fed block's planned moment to the call of `feed()`.
    fed_late: Lateness,
    /// The desk's state as the measured part begins and as it ends.
    before: Value,
    after: Value,
    /// What was done meanwhile gave this.
    done: T,
}

/// Feeds `feeds` to the desk in blocks of `source_block`, in real time, while `during`
/// runs from the start of the measured part.
fn run<T>(
    desk: &Console,
    feeds: &[Feed],
    source_block: usize,
    span: Span,
    during: impl FnOnce(Timeline) -> Res<T>,
) -> Res<Run<T>> {
    let room = Taken::with_room(desk.settings().block, span.total() + SECOND);
    let taken = Arc::new(Mutex::new(room));
    let tap = {
        let taken = taken.clone();
        desk.output().tap(move |f| {
            let mut t = taken.lock().unwrap_or_else(PoisonError::into_inner);
            t.take(f);
        })
    };
    let line = Timeline {
        base: mono_ns() + 50_000_000,
    };
    let (fed, before, after, done) = std::thread::scope(|s| {
        let feeder = s.spawn(move || feed_all(desk, feeds, source_block, span, line));
        // Asked for a little early: the state takes the desk for a moment.
        line.wait(span.settle - SECOND / 4);
        let before = desk.state();
        line.wait(span.settle);
        let done = during(line);
        line.wait(span.end());
        let after = desk.state();
        (feeder.join(), before, after, done)
    });
    let fed_late = fed.map_err(|_| "the feeding thread stopped")??;
    std::thread::sleep(Duration::from_millis(50));
    drop(tap);
    let taken = std::mem::take(&mut *taken.lock().unwrap_or_else(PoisonError::into_inner));
    Ok(Run {
        heard: taken.lay(line, span)?,
        fed_late,
        before,
        after,
        done: done?,
    })
}

fn feed_all(
    desk: &Console,
    feeds: &[Feed],
    source_block: usize,
    span: Span,
    line: Timeline,
) -> Res<Lateness> {
    // As a sound program's own thread does. Refused, it goes on at normal priority.
    idn_common::rt::audio_this_thread();
    let mut late = Lateness::default();
    let mut blocks: Vec<Vec<Vec<f32>>> = feeds
        .iter()
        .map(|f| vec![signal::silence(source_block); f.channels.len()])
        .collect();
    for start in (0..span.total()).step_by(source_block) {
        for (feed, block) in feeds.iter().zip(&mut blocks) {
            for (to, from) in block.iter_mut().zip(&feed.channels) {
                let end = (start + source_block).min(from.len());
                let part = from.get(start..end).unwrap_or(&[]);
                to[..part.len()].copy_from_slice(part);
                to[part.len()..].fill(0.0);
            }
        }
        late.add(line.wait(start));
        for (feed, block) in feeds.iter().zip(&blocks) {
            desk.feed(feed.name, feed.first, HZ, block)?;
        }
    }
    for feed in feeds {
        desk.feed_stop(feed.name);
    }
    Ok(late)
}

/// A desk alone with a block of `block`: channel 1 hard left and channel 2 hard right, so
/// that each is alone on its side of the main mix. Hard over, a channel at 0 dB has a gain
/// of 1 there. Everything else is as a new desk has it.
fn new_desk(block: usize) -> Res<Console> {
    let desk = Console::start(ConsoleConfig {
        name: "Baseline desk".into(),
        channels: CHANNELS,
        rate: Some(HZ),
        block: Some(block),
        mdns: Some(false),
        // No flow to phones: it is not in the sound's path, and its port may be in use.
        iem: IemConfig {
            port: None,
            multicast: false,
            ..IemConfig::default()
        },
        ..ConsoleConfig::default()
    })
    .map_err(|e| format!("the desk did not start: {e}"))?;
    if desk.settings().block != block {
        return Err(format!("the desk did not take a block of {block}"));
    }
    desk.channel(1, &json!({"pan": -1.0}))?;
    desk.channel(2, &json!({"pan": 1.0}))?;
    desk.patch_output(INPUT_1 + 1, "in:1")?;
    desk.patch_output(INPUT_2 + 1, "in:2")?;
    Ok(desk)
}

fn nothing(_: Timeline) -> Res<()> {
    Ok(())
}

// ---- Clicks ----

fn click_sound(span: Span) -> Vec<f32> {
    signal::clicks(span.total(), CLICK_EVERY, CLICK_EVERY / 2)
        .iter()
        .map(|x| x * CLICK)
        .collect()
}

/// Where the clicks of the measured part were sent.
fn clicks_sent(span: Span) -> Vec<usize> {
    (CLICK_EVERY / 2..span.end())
        .step_by(CLICK_EVERY)
        .filter(|&at| at >= span.settle)
        .collect()
}

/// The clicks of one channel on their way.
struct Way {
    /// Handed to feed() → on the desk's input, as the desk took it for its block.
    to_input: ClickDelays,
    /// On the desk's input → in the main mix.
    in_desk: ClickDelays,
    /// Handed to feed() → in the main mix.
    whole: ClickDelays,
}

fn way(heard: &Heard, span: Span, input: usize, side: usize) -> Way {
    let sent = clicks_sent(span);
    let of = |from: &[usize], output: usize, least: i64| {
        delays_of_clicks(from, &heard.sound[output], least..FARTHEST, CLICK_HEARD)
    };
    let to_input = of(&sent, input, 0);
    let on_input: Vec<usize> = sent
        .iter()
        .zip(&to_input.delays)
        .filter_map(|(&at, d)| d.and_then(|d| usize::try_from(at as i64 + d).ok()))
        .collect();
    Way {
        in_desk: of(&on_input, side, -64),
        whole: of(&sent, side, 0),
        to_input,
    }
}

/// How many samples later each click came by `a` than by `b`.
fn later(a: &ClickDelays, b: &ClickDelays) -> Vec<f64> {
    a.delays
        .iter()
        .zip(&b.delays)
        .filter_map(|(a, b)| Some((a.as_ref()? - b.as_ref()?) as f64))
        .collect()
}

fn smp(samples: f64) -> String {
    format!("{samples:.1} smp ({:.2} ms)", samples * 1000.0 / RATE)
}

fn spread(values: &[f64]) -> String {
    if values.is_empty() {
        return "not heard".into();
    }
    let least = values.iter().copied().fold(f64::INFINITY, f64::min);
    let most = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    format!(
        "{least:.0} / {mean:.1} / {most:.0} smp ({:.2} ms)",
        mean * 1000.0 / RATE
    )
}

fn click_text(d: &ClickDelays) -> String {
    let heard: Vec<f64> = d.delays.iter().flatten().map(|&x| x as f64).collect();
    let lost = d.delays.len() - heard.len();
    let mut text = spread(&heard);
    if lost > 0 {
        text += &format!(", {lost} of {} clicks not heard", d.delays.len());
    }
    text
}

// ---- What the desk says of itself ----

/// A figure of the state in ms, by its place there.
fn stated(state: &Value, place: &str) -> Option<f64> {
    state.pointer(place).and_then(Value::as_f64)
}

/// The figure `name` of the state with its samples beside it.
fn said(state: &Value, name: &str, place: &str) -> String {
    match stated(state, place) {
        Some(ms) => format!("{name} {ms:.2} ms ({:.0} smp)", ms * RATE / 1000.0),
        None => format!("{name}: not given"),
    }
}

/// Every figure the desk states about delay, named as in its state.
const STATED: [(&str, &str); 9] = [
    ("latency.input_ms", "/latency/input_ms"),
    ("latency.block_ms", "/latency/block_ms"),
    ("latency.plugins_ms", "/latency/plugins_ms"),
    ("latency.denoise_ms", "/latency/denoise_ms"),
    ("latency.bus_denoise_ms[main]", "/latency/bus_denoise_ms/0"),
    (
        "latency.outputs_late_ms[main L]",
        "/latency/outputs_late_ms/0",
    ),
    ("latency.output_delay_ms", "/latency/output_delay_ms"),
    ("latency.total_ms", "/latency/total_ms"),
    ("latency_ms", "/latency_ms"),
];

static NOTHING: Value = Value::Null;

/// A feed's figures in the state.
fn source<'a>(state: &'a Value, feed: &str) -> &'a Value {
    state["lanes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|l| l["feed"] == feed)
        .unwrap_or(&NOTHING)
}

/// Whether the desk and this machine kept up: without it no other figure means much.
fn health<T>(table: &mut Table, run: &Run<T>, feeds: &[Feed]) {
    let more = |place: &str| {
        stated(&run.after, place).unwrap_or(0.0) - stated(&run.before, place).unwrap_or(0.0)
    };
    table.row(
        "due → handed out by the tap",
        run.heard.late.text(),
        "the desk's work and its output thread",
    );
    table.row(
        "planned → handed to feed()",
        run.fed_late.text(),
        "this program's own lateness",
    );
    table.row(
        "did the desk keep up",
        format!(
            "{} blocks missing, {} stamps off, fell behind {}×",
            run.heard.missing,
            run.heard.off_grid,
            more("/behind/count")
        ),
        format!(
            "clock {}, real-time {}, slow blocks {}",
            run.after["clock"]["source"],
            run.after["clock_realtime"],
            more("/slow_blocks")
        ),
    );
    for feed in feeds {
        let (was, is) = (
            source(&run.before, feed.name),
            source(&run.after, feed.name),
        );
        let f = |v: &Value, k: &str| v[k].as_f64().unwrap_or(f64::NAN);
        table.row(
            &format!("the sound of feed \"{}\"", feed.name),
            format!(
                "{} samples missing, its delay rose {}×",
                f(is, "missing_samples") - f(was, "missing_samples"),
                f(is, "rises") - f(was, "rises")
            ),
            format!(
                "delay_ms {:.2} then {:.2}, target_ms {:.2}, clock {}",
                f(was, "delay_ms"),
                f(is, "delay_ms"),
                f(is, "target_ms"),
                is["clock"]
            ),
        );
    }
}

// ---- The cases ----

fn progress(what: &str) {
    eprintln!("… {what}");
}

/// The delay from input to main output, at each block size up to 128, and for a source
/// that hands over blocks of 10 ms.
fn delays(table: &mut Table, span: Span) -> Res<()> {
    let sizes = BLOCKS.into_iter().filter(|&b| b <= 128);
    let ways = sizes.map(|b| (b, b)).chain([(BLOCK, SECOND / 100)]);
    for (block, source_block) in ways {
        let title = format!(
            "Delay, input → main output: desk block {block}, fed in blocks of {source_block}"
        );
        progress(&title);
        table.section(&title);
        let desk = new_desk(block)?;
        let feeds = [Feed {
            name: "clicks",
            first: 1,
            channels: vec![click_sound(span)],
        }];
        let run = run(&desk, &feeds, source_block, span, nothing)?;
        let way = way(&run.heard, span, INPUT_1, LEFT);
        table.row(
            "feed() → main out",
            click_text(&way.whole),
            said(&run.after, "latency.total_ms", "/latency/total_ms"),
        );
        let total = stated(&run.after, "/latency/total_ms").map(|ms| ms * RATE / 1000.0);
        if let (Some(real), Some(total)) = (way.whole.mean, total) {
            table.row(
                "  real less stated",
                smp(real - total),
                "0 if the desk is right",
            );
        }
        table.row(
            "feed() → desk input",
            click_text(&way.to_input),
            said(&run.after, "latency.input_ms", "/latency/input_ms"),
        );
        table.row(
            "desk input → main out",
            click_text(&way.in_desk),
            said(
                &run.after,
                "latency.outputs_late_ms[main L]",
                "/latency/outputs_late_ms/0",
            ),
        );
        for (name, place) in STATED {
            table.row("  the desk states", "", said(&run.after, name, place));
        }
        health(table, &run, &feeds);
    }
    Ok(())
}

/// Two inputs with the same clicks, both in one feed and each in a feed of its own.
fn lineup(table: &mut Table, span: Span) -> Res<()> {
    let clicks = click_sound(span);
    let one = vec![Feed {
        name: "both",
        first: 1,
        channels: vec![clicks.clone(), clicks.clone()],
    }];
    // Each feed is played by a delay of its own, which it finds by itself.
    let two = vec![
        Feed {
            name: "first",
            first: 1,
            channels: vec![clicks.clone()],
        },
        Feed {
            name: "second",
            first: 2,
            channels: vec![clicks],
        },
    ];
    for (what, feeds) in [("in one feed", one), ("in a feed each", two)] {
        let title = format!("Line-up of two inputs with the same clicks, {what}");
        progress(&title);
        table.section(&title);
        let desk = new_desk(BLOCK)?;
        let run = run(&desk, &feeds, BLOCK, span, nothing)?;
        let first = way(&run.heard, span, INPUT_1, LEFT);
        let second = way(&run.heard, span, INPUT_2, RIGHT);
        let apart = |a: &ClickDelays, b: &ClickDelays| spread(&later(a, b));
        table.row(
            "input 2 later than 1, main mix",
            apart(&second.whole, &first.whole),
            "no figure of its own",
        );
        table.row(
            "input 2 later than 1, at the desk input",
            apart(&second.to_input, &first.to_input),
            "",
        );
        let part = |o: usize| &run.heard.sound[o][span.settle..span.end()];
        table.row(
            "the same by correlation, main mix",
            match_text(line_up(part(LEFT), part(RIGHT), FARTHEST as usize)),
            "",
        );
        health(table, &run, &feeds);
    }
    Ok(())
}

fn match_text(d: Option<Delay>) -> String {
    match d {
        Some(d) => format!("{}, gain {:.2}", smp(d.exact()), d.gain),
        None => "no clear match".into(),
    }
}

/// Channel 1 with a stage on it and channel 2 without, fed with the same sound.
///
/// The noise suppressors take clicks for noise. So their line-up is measured with their
/// amount at 0, where the sound passes unchanged but as late as ever, and once more at
/// their full amount with a sound like a voice, found again by correlation.
///
/// Plugins may add delay too, but they need the helper program and a plugin on this
/// machine: not measured here.
fn stages(table: &mut Table, span: Span) -> Res<()> {
    // None of these states a delay: they work without looking ahead. Set so that they
    // run but leave the clicks alone.
    let dynamics = json!({
        "gate": {"on": true, "range": 0.0},
        "comp": {"on": true, "threshold": 0.0},
        "deesser": {"on": true, "threshold": 0.0, "range": 0.0},
        "limiter": {"on": true, "ceiling": 0.0},
    });
    let suppress = |kind: &str, amount: f64| {
        json!({
            "denoise": true,
            "denoise_kind": kind,
            "denoise_amount": amount,
        })
    };
    let on_channel = [
        ("gate, compressor, de-esser and limiter", dynamics, true),
        (
            "low-delay noise suppression, amount 0",
            suppress("low_delay", 0.0),
            true,
        ),
        (
            "speech noise suppression, amount 0",
            suppress("speech", 0.0),
            true,
        ),
        (
            "low-delay noise suppression, amount 100",
            suppress("low_delay", 100.0),
            false,
        ),
        (
            "speech noise suppression, amount 100",
            suppress("speech", 100.0),
            false,
        ),
    ];
    for (stage, patch, clicks) in on_channel {
        let desk = new_desk(BLOCK)?;
        desk.channel(1, &patch)?;
        stage_run(table, span, &desk, &format!("{stage} on channel 1"), clicks)?;
    }
    let desk = new_desk(BLOCK)?;
    desk.bus("main", &suppress("low_delay", 0.0))?;
    let stage = "low-delay noise suppression, amount 0, on the main bus";
    stage_run(table, span, &desk, stage, true)
}

fn stage_run(table: &mut Table, span: Span, desk: &Console, stage: &str, clicks: bool) -> Res<()> {
    let title = format!("Delay-adding stage: {stage}");
    progress(&title);
    table.section(&title);
    let sound = if clicks {
        click_sound(span)
    } else {
        voice(span.total())
    };
    let feeds = [Feed {
        name: "both",
        first: 1,
        channels: vec![sound.clone(), sound],
    }];
    let run = run(desk, &feeds, BLOCK, span, nothing)?;
    let total = said(&run.after, "latency.total_ms", "/latency/total_ms");
    let late = said(
        &run.after,
        "latency.outputs_late_ms[main L]",
        "/latency/outputs_late_ms/0",
    );
    if clicks {
        let with = way(&run.heard, span, INPUT_1, LEFT);
        let without = way(&run.heard, span, INPUT_2, RIGHT);
        table.row(
            "channel 1, feed() → main out",
            click_text(&with.whole),
            total,
        );
        table.row(
            "channel 2, feed() → main out",
            click_text(&without.whole),
            "",
        );
        table.row(
            "channel 1, desk input → main out",
            click_text(&with.in_desk),
            late,
        );
        table.row(
            "channel 2, desk input → main out",
            click_text(&without.in_desk),
            "",
        );
        table.row(
            "channel 1 later than channel 2",
            spread(&later(&with.whole, &without.whole)),
            "0 if they are lined up",
        );
    } else {
        let part = |o: usize| &run.heard.sound[o][span.settle..span.end()];
        let far = FARTHEST as usize;
        table.row(
            "channel 1, desk input → main out",
            match_text(delay(part(INPUT_1), part(LEFT), far)),
            late,
        );
        table.row(
            "channel 2, desk input → main out",
            match_text(delay(part(INPUT_2), part(RIGHT), far)),
            "",
        );
        table.row(
            "channel 1 later than channel 2",
            match_text(line_up(part(RIGHT), part(LEFT), far)),
            "0 if they are lined up",
        );
    }
    for (name, place) in STATED {
        if stated(&run.after, place) != Some(0.0) {
            table.row("  the desk states", "", said(&run.after, name, place));
        }
    }
    health(table, &run, &feeds);
    Ok(())
}

/// A sound like a voice: a gliding tone with its harmonics, in syllables, with a little
/// breath. The glide makes it match itself at one place only.
fn voice(n: usize) -> Vec<f32> {
    let breath = signal::noise(&mut Rng::new(7), 0.02, n);
    let mut cycles = 0.0f64;
    breath
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            let t = i as f64 / RATE;
            let glide = 0.15 * (TAU * 0.7 * t).sin() + 0.1 * (TAU * 1.9 * t).sin();
            cycles = (cycles + 140.0 * (1.0 + glide) / RATE).fract();
            let sum: f64 = (1..=20)
                .map(|h| (TAU * cycles * f64::from(h)).sin() / f64::from(h))
                .sum();
            let syllable = (TAU * 1.7 * t).sin().powi(2);
            (syllable * (0.2 * sum + f64::from(b))) as f32
        })
        .collect()
}

const STEP_HZ: f64 = 3_000.0;
const STEP_HEIGHT: f64 = 0.5;
/// A change that takes this long or longer (2 ms) counts as a fade, not as a fault.
const FAULT_WINDOW: usize = 96;
/// Heights are read over this many samples, one cycle: a sudden step reads as a fade of
/// about this length.
const FADE_WINDOW: usize = 16;

/// A steady tone while the channel is muted, turned down and given another input.
fn steps(table: &mut Table, span: Span) -> Res<()> {
    let changes = [
        ("mute", json!({"mute": true})),
        ("unmute", json!({"mute": false})),
        ("fader 0 → −12 dB", json!({"fader": -12.0})),
        ("fader −12 → 0 dB", json!({"fader": 0.0})),
        ("source input 1 → 2", json!({"source": 2})),
        ("source input 2 → 1", json!({"source": 1})),
    ];
    // One change a second, each at least three times.
    let rounds = (span.measure / SECOND / changes.len()).max(3);
    let span = Span {
        measure: rounds * changes.len() * SECOND,
        ..span
    };
    progress("Steps");
    table.section(&format!(
        "Steps: a tone of {STEP_HZ} Hz at {STEP_HEIGHT}, each change {rounds}×, the worst of them"
    ));
    let desk = new_desk(BLOCK)?;
    // Input 2 is heard by way of channel 1 only.
    desk.channel(2, &json!({"main": false}))?;
    // Input 2 has the tone a quarter cycle on: a hard switch between them is a jump.
    let tone = |phase| signal::tone_from(RATE, STEP_HZ, STEP_HEIGHT, phase, span.total());
    let feeds = [Feed {
        name: "tones",
        first: 1,
        channels: vec![tone(0.0), tone(FRAC_PI_2)],
    }];
    let run = run(&desk, &feeds, BLOCK, span, |line| {
        let mut times = Vec::new();
        for i in 0..rounds * changes.len() {
            line.wait(span.settle + i * SECOND + SECOND / 4);
            // The change is in force from some block between these two moments.
            let asked = mono_ns();
            desk.channel(1, &changes[i % changes.len()].1)?;
            times.push((line.position(asked), line.position(mono_ns())));
        }
        Ok(times)
    })?;
    let main = &run.heard.sound[LEFT];
    let measured = &main[span.settle..span.end()];
    let least = STEP_HEIGHT / 1000.0;
    let faults = tone_faults(measured, RATE, STEP_HZ, FAULT_WINDOW, least);
    // The stretch of the sound that belongs to a change: until 0.3 s after it.
    let stretches: Vec<(usize, usize)> = run
        .done
        .iter()
        .map(|&(from, to)| (from as usize - 1_000, to as usize + 3 * SECOND / 10))
        .collect();
    let worst = |own: &dyn Fn(usize) -> bool| {
        let size = faults
            .iter()
            .filter(|f| own(f.at + span.settle))
            .map(|f| f.size)
            .fold(0.0, f64::max);
        if size > 0.0 {
            format!(
                "fault {size:.4} ({:.1} dB to the tone)",
                db(size / STEP_HEIGHT)
            )
        } else {
            "no fault".into()
        }
    };
    for (k, (what, _)) in changes.iter().enumerate() {
        let own: Vec<(usize, usize)> = stretches
            .iter()
            .copied()
            .skip(k)
            .step_by(changes.len())
            .collect();
        let fault = worst(&|at| own.iter().any(|&(from, to)| (from..to).contains(&at)));
        let fades: Vec<Fade> = own
            .iter()
            .filter_map(|&(from, to)| fade(main.get(from..to)?))
            .collect();
        let lengths: Vec<f64> = fades.iter().map(|f| f.length as f64).collect();
        let heights = fades.last().map_or(String::new(), |f| {
            format!(
                "height {:.3} → {:.3}, lowest {:.3}",
                f.before, f.after, f.lowest
            )
        });
        table.row(what, fault, "");
        table.row("  its fade", spread(&lengths), heights);
    }
    let apart = |at: usize| !stretches.iter().any(|&(from, to)| (from..to).contains(&at));
    table.row("between the changes", worst(&apart), "");
    table.row(
        "how to read it",
        "",
        format!(
            "faults under {:.0} dB are not looked for; a fade of {FAULT_WINDOW} smp or more is no \
             fault; a hard step reads as a fade of about {FADE_WINDOW} smp",
            db(least / STEP_HEIGHT)
        ),
    );
    health(table, &run, &feeds);
    Ok(())
}

struct Fade {
    /// From the first moment the height leaves what it was to the last moment it is not
    /// yet what it becomes (each by 2 % of the larger), in samples.
    length: usize,
    before: f64,
    after: f64,
    lowest: f64,
}

/// The fade in a stretch that begins and ends with a steady tone (or silence).
fn fade(part: &[f32]) -> Option<Fade> {
    let shape = fade_shape(part, RATE, STEP_HZ, FADE_WINDOW, 1);
    let steady = 500;
    if shape.len() < 4 * steady {
        return None;
    }
    let mean = |s: &[idn_sound_bench::measure::steps::Height]| {
        s.iter().map(|h| h.height).sum::<f64>() / s.len() as f64
    };
    let before = mean(&shape[..steady]);
    let after = mean(&shape[shape.len() - steady..]);
    let near = 0.02 * before.max(after);
    let leaves = shape.iter().position(|h| (h.height - before).abs() > near);
    let arrives = shape.iter().rposition(|h| (h.height - after).abs() > near);
    let length = match (leaves, arrives) {
        (Some(from), Some(to)) if to >= from => to - from + 1,
        _ => 0,
    };
    Some(Fade {
        length,
        before,
        after,
        lowest: shape.iter().map(|h| h.height).fold(f64::INFINITY, f64::min),
    })
}

/// A power of two, as the spectrum wants it: 1.4 s.
const SPECTRUM: usize = 65_536;
const TONE_DB: f64 = -1.0;

/// A tone at −1 dBFS through one channel, and two at full scale summed.
fn quality(table: &mut Table, span: Span) -> Res<()> {
    let hz = signal::on_bin(RATE, SPECTRUM, 997.0);
    progress("Quality");
    table.section(&format!(
        "Quality: {hz:.2} Hz at {TONE_DB} dBFS through one channel at unity, hard left"
    ));
    let tone = signal::tone(RATE, hz, from_db(TONE_DB), span.total());
    let desk = new_desk(BLOCK)?;
    let feeds = [Feed {
        name: "tone",
        first: 1,
        channels: vec![tone.clone()],
    }];
    let single = run(&desk, &feeds, BLOCK, span, nothing)?;
    drop(desk);
    let part = |heard: &Heard, o: usize| heard.sound[o][span.settle..span.end()].to_vec();
    for (what, output) in [
        ("main out, by feed()", LEFT),
        ("desk input, by feed()", INPUT_1),
    ] {
        let sound = part(&single.heard, output);
        quality_rows(table, what, &sound, hz, TONE_DB);
    }
    health(table, &single, &feeds);
    // The same through the desk's blocks run by hand: without the feed's delay and without
    // a clock. This is what the desk's own work does to the sound.
    for (what, pan, expected) in [
        ("main out, blocks by hand", -1.0, TONE_DB),
        // The pan law takes 3 dB off each side in the middle.
        (
            "main L, blocks by hand, pan centre",
            0.0,
            TONE_DB + db(0.5f64.sqrt()),
        ),
    ] {
        let sound = by_hand(std::slice::from_ref(&tone), pan)?;
        quality_rows(table, what, &sound[span.settle..span.end()], hz, expected);
    }

    progress("Quality: over full scale");
    table.section(
        "Over full scale: two channels at 0 dBFS with the same tone, both hard left (+6 dB)",
    );
    let full = signal::tone(RATE, hz, 1.0, span.total());
    let desk = new_desk(BLOCK)?;
    desk.channel(2, &json!({"pan": -1.0}))?;
    let feeds = [Feed {
        name: "tones",
        first: 1,
        channels: vec![full.clone(), full],
    }];
    let sum = run(&desk, &feeds, BLOCK, span, nothing)?;
    let sound = part(&sum.heard, LEFT);
    let top = peak(&sound);
    table.row(
        "main out, peak",
        format!("{top:.4} ({:+.2} dBFS)", db(top)),
        "2.0 (+6.02 dBFS) if nothing holds it",
    );
    table.row(
        "main out, samples at 1.0 or above",
        format!("{} of {}", clips(&sound), sound.len()),
        "a card or a file of whole numbers cuts these off",
    );
    quality_rows(table, "main out", &sound, hz, db(2.0));
    health(table, &sum, &feeds);
    Ok(())
}

/// The quality in each whole stretch of the sound, the worst of them given.
fn quality_rows(table: &mut Table, what: &str, sound: &[f32], hz: f64, expected_db: f64) {
    let all: Vec<ToneQuality> = sound
        .as_chunks::<SPECTRUM>()
        .0
        .iter()
        .filter_map(|part| tone_quality(part, RATE, hz))
        .collect();
    let by_noise = |a: &&ToneQuality, b: &&ToneQuality| a.thd_n_db.total_cmp(&b.thd_n_db);
    let (Some(best), Some(worst)) = (all.iter().min_by(by_noise), all.iter().max_by(by_noise))
    else {
        table.row(what, "no tone found, or too few seconds", "");
        return;
    };
    let spur = worst.worst_spur.map_or("none".into(), |s| {
        format!("{:.1} dB at {:.1} Hz", s.db, s.hz)
    });
    let error = all
        .iter()
        .map(|q| q.level_db - expected_db)
        .max_by(|a, b| a.abs().total_cmp(&b.abs()))
        .unwrap_or(f64::NAN);
    table.row(
        &format!("{what}: THD+N"),
        format!(
            "{:.1} dB (best stretch {:.1})",
            worst.thd_n_db, best.thd_n_db
        ),
        format!("harmonics alone {:.1} dB", worst.thd_db),
    );
    table.row(
        &format!("{what}: worst spur"),
        spur,
        format!("tone found at {:.3} Hz", worst.hz),
    );
    table.row(
        &format!("{what}: level error"),
        format!("{error:+.4} dB"),
        format!("{expected_db:.2} dBFS expected"),
    );
}

/// The main mix's left side of a desk whose blocks are run one after another, as fast as
/// they go: `inputs` on its first channels, all with the pan `pan`. No delay of waiting is
/// in this, only the desk's own work.
fn by_hand(inputs: &[Vec<f32>], pan: f32) -> Res<Vec<f32>> {
    std::thread::scope(|s| {
        let desk = s.spawn(|| {
            // As the desk's own clock thread does.
            idn_common::rt::flush_denormals();
            let mut desk = Desk::with_block(CHANNELS, CHANNELS, OUTPUTS, BLOCK);
            let mut settings = desk.settings().clone();
            for c in &mut settings.channels {
                c.shown = Some(true);
                c.pan = pan;
            }
            desk.set(settings, false);
            let samples = inputs.first().map_or(0, Vec::len);
            let mut input = vec![signal::silence(BLOCK); CHANNELS];
            let mut out = vec![signal::silence(BLOCK); OUTPUTS];
            let mut heard = Vec::with_capacity(samples + BLOCK);
            for start in (0..samples).step_by(BLOCK) {
                for (to, from) in input.iter_mut().zip(inputs) {
                    let part = &from[start..(start + BLOCK).min(from.len())];
                    to[..part.len()].copy_from_slice(part);
                    to[part.len()..].fill(0.0);
                }
                desk.process(&input, &mut out);
                heard.extend_from_slice(&out[LEFT]);
            }
            heard
        });
        desk.join()
            .map_err(|_| "the desk run by hand stopped".into())
    })
}

// ---- The table ----

/// Rows of a figure, what was measured and what the desk says of it, under headings.
#[derive(Default)]
struct Table(Vec<Line>);

enum Line {
    Section(String),
    Row([String; 3]),
}

impl Table {
    fn section(&mut self, title: &str) {
        self.0.push(Line::Section(title.into()));
    }

    fn row(&mut self, figure: &str, measured: impl Into<String>, desk: impl Into<String>) {
        let row = [figure.into(), measured.into(), desk.into()];
        self.0.push(Line::Row(row));
    }

    fn print(&self) {
        let heads = ["Figure", "Measured", "The desk's own figure, or a note"];
        let width = |column: usize| {
            self.0
                .iter()
                .filter_map(|line| match line {
                    Line::Row(row) => Some(row[column].chars().count()),
                    Line::Section(_) => None,
                })
                .chain([heads[column].len()])
                .max()
                .unwrap_or(0)
        };
        let (a, b) = (width(0), width(1));
        println!("\n{:<a$}  {:<b$}  {}", heads[0], heads[1], heads[2]);
        for line in &self.0 {
            match line {
                Line::Section(title) => println!("\n{title}"),
                Line::Row([figure, measured, desk]) => {
                    let text = format!("{figure:<a$}  {measured:<b$}  {desk}");
                    println!("{}", text.trim_end());
                }
            }
        }
    }
}
