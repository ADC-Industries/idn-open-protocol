//! The switcher's sound, tied into the switcher ([`timed_sound`] is what makes one mix of it,
//! [`timed_sides`] the sounds beside the program's). A sound thread
//! makes it, a thread beside it hands it on ([`send_sound`]), and the frame clock only says,
//! each frame, what is to be heard from the frame's own moment on ([`TimedPlan`]): held up,
//! it changes nothing in the sound that goes out.
//!
//! Where each is placed: a sound with pictures lies at the moment its picture is due in the
//! program, which is what that picture is stamped with, so a number means the same moment in
//! the program, a mix, the preview and every recording. The soloed inputs in the monitor go
//! with no picture: they are placed when they were taken.

use super::timed_clock::{Follow, INNER, Shown, mono_of};
use super::timed_sides::{
    AllMixes, Ask, Gone, Hand, MOST_SIDES, PROGRAM, Placed, SideOut, Told, Who, steady,
};
use super::timed_sound::{
    Figures, Given, MOST_VOICES, Order, Plan, SourceIn, Tap, TimedMix, TimedSettings, Trusted,
};
use super::*;
use idn_dsp::denoise::RateDenoiser;
use idn_open_protocol::discovery::split_full_name;
use idn_open_protocol::node::routing::{DelayMode, Route, RoutePlayout, RoutedBlock};
use idn_sound::delay::{NetWait, too_short_ms};
use idn_sound::ends::Grade;
use idn_sound::ring::Reader;
use idn_sound::still::Still;
use idn_sound::time::{Clock as Counts, Ns, SampleNo, length_ns, sample_at, samples_up};
use std::sync::atomic::{AtomicI64, AtomicU32};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

/// Orders that may wait for the sound thread, and stretches of sound for the sender.
const ORDERS: usize = 512;
const GIVEN: usize = 8192;

/// The sound thread looks for orders this often at least, and sleeps no shorter than this,
/// in nanoseconds.
const LOOKS_NS: i64 = 2_000_000;
pub(super) const NAP_NS: i64 = 50_000;

/// A picture's age outside of these is none: its stamps are not of its sound's clock, 100 ns.
const AGE_LEAST: i64 = -1_000_000;
const AGE_MOST: i64 = 20_000_000;

/// The time of the machine's clock as its steady clock (`ptp::mono_ns`) shows `mono`, and
/// which clock that is. No lock and no memory taken.
fn clock_at(mono: i64) -> (Ns, Counts) {
    idn_audio::timed::at(mono)
}

/// The steady time now, the clock's time at that moment, and which clock it is.
fn read_clock() -> (i64, Ns, Counts) {
    let mono = idn_open_protocol::ptp::mono_ns();
    let (now, clock) = clock_at(mono);
    (mono, now, clock)
}

/// How late a stretch of sound may be handed on before it is counted, in nanoseconds:
/// `IDN_SWITCHER_SEND_LATE_MS`, else `or`.
fn send_late_ns(or: i64) -> i64 {
    idn_common::switches::value("IDN_SWITCHER_SEND_LATE_MS")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map_or(or, |v| (v.clamp(0.0, 1000.0) * 1e6) as i64)
}

/// How much of a stretch of sound is taken off a wait for the pictures, in hundredths:
/// `IDN_SWITCHER_SOUND_AHEAD_PCT`, else `or`.
fn ahead_pct(or: u32) -> u32 {
    idn_common::switches::value("IDN_SWITCHER_SOUND_AHEAD_PCT")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(or, |v| v.min(100))
}

/// How late what was made is handed on.
#[derive(Default)]
pub(super) struct SentLate {
    /// Stretches handed on later than allowed, and the most any was late, in nanoseconds.
    times: AtomicU64,
    worst_ns: AtomicI64,
}

impl SentLate {
    /// A stretch begins to be handed on `late` after its last sample was due to be there.
    /// Under `allowed` it isn't counted.
    pub(super) fn note(&self, late: Ns, allowed: i64) {
        let late = late.clamp(0, Ns::from(i64::MAX)) as i64;
        self.worst_ns.fetch_max(late, Ordering::Relaxed);
        if late > allowed {
            self.times.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// What the threads that bring sound, make it, send it and decide on it share.
pub(super) struct Timed {
    pub(super) rate: u32,
    pub(super) settings: TimedSettings,
    /// The machine's clock, followed by the sound thread alone, and what it says of it to the
    /// others.
    follow: Mutex<Follow>,
    pub(super) clock: Arc<Shown>,
    /// The sound thread's alone, held for as long as it runs: here so that the sound goes on
    /// where it was when the thread is started again after a panic.
    mix: Mutex<AllMixes>,
    /// To the sound thread, and back from it.
    orders: SyncSender<Ask>,
    orders_rx: Mutex<Receiver<Ask>>,
    gone: SyncSender<Gone>,
    gone_rx: Mutex<Receiver<Gone>>,
    /// What was made, with the id of its mix, for the sender (its thread's alone, as `mix`
    /// is).
    given: SyncSender<(u64, Given)>,
    pub(super) given_rx: Mutex<Receiver<(u64, Given)>>,
    /// The program's sound by its numbers, for the sender and as the other mixes hear it.
    pub(super) program: [Reader; 2],
    program_tap: Arc<Tap>,
    /// The mixes beside the program's, and the next one's id (the program's is
    /// [`PROGRAM`]).
    pub(super) sides: Mutex<Vec<Arc<SideOut>>>,
    side_ids: AtomicU64,
    /// The next voice's name.
    ids: AtomicU64,
    /// How long a source's network is waited for: every source's, from its next block on.
    net_wait: Arc<Mutex<NetWait>>,
    /// The share of a source's delay that is waited on top, in hundredths: every source's,
    /// from its next block on.
    safety_pct: Arc<AtomicU32>,
    /// When the sound thread stood still: what came meanwhile was not late on its way.
    still: Arc<Still>,
    /// The sound routed here, by its sender and the pair of the receiver it goes to (0: the
    /// program's, then the mix slots').
    routed: Mutex<BTreeMap<(String, usize), SourceIn>>,
    /// The sound card's.
    card: Mutex<Option<Arc<Tap>>>,
    /// How the program's and the others are going (the sound thread never waits for this
    /// lock), and stretches the sender's queue had no place for.
    figures: Mutex<(Figures, Vec<(u64, Figures)>)>,
    unsent: AtomicU64,
    pub(super) sent_late: SentLate,
    /// Sources of the program's that there was no voice for, in the last frame's plan.
    left_out: AtomicU64,
}

impl Timed {
    /// For a program at `rate`.
    pub(super) fn new(rate: u32) -> Timed {
        idn_audio::timed::name_machine_clock();
        let usual = TimedSettings::default();
        let settings = TimedSettings {
            send_late_ns: send_late_ns(usual.send_late_ns),
            ahead_pct: ahead_pct(usual.ahead_pct),
            ..usual
        };
        let follow = Follow::new(rate, &settings, read_clock());
        let (mix, program) = TimedMix::new(rate, settings);
        let (orders, orders_rx) = sync_channel(ORDERS);
        let (gone, gone_rx) = sync_channel(ORDERS);
        let (given, given_rx) = sync_channel(GIVEN);
        let at_once = samples_up(settings.hand_on_ns, rate).max(1) as usize;
        Timed {
            rate,
            settings,
            clock: follow.shown(),
            follow: Mutex::new(follow),
            program_tap: mix.tap(),
            mix: Mutex::new(AllMixes::new(mix, at_once)),
            orders,
            orders_rx: Mutex::new(orders_rx),
            gone,
            gone_rx: Mutex::new(gone_rx),
            given,
            given_rx: Mutex::new(given_rx),
            program,
            sides: Mutex::default(),
            side_ids: AtomicU64::new(PROGRAM + 1),
            ids: AtomicU64::new(1),
            net_wait: Arc::default(),
            safety_pct: Arc::new(AtomicU32::new(settings.safety.share_pct)),
            still: Arc::default(),
            routed: Mutex::default(),
            card: Mutex::new(None),
            figures: Mutex::new((Figures::default(), Vec::with_capacity(MOST_SIDES))),
            unsent: AtomicU64::new(0),
            sent_late: SentLate::default(),
            left_out: AtomicU64::new(0),
        }
    }

    /// The receiving side of one more source that comes over a network.
    pub(super) fn source(&self) -> SourceIn {
        SourceIn::new(self.rate, self.settings)
            .waiting(self.net_wait.clone())
            .sharing(self.safety_pct.clone())
            .excused_by(self.still.clone())
    }

    /// How long a source's network is waited for from here on.
    pub(super) fn set_net_wait(&self, wait: NetWait) {
        *self.net_wait.lock_ok() = wait;
    }

    /// How much of its own way's delay a source is waited for on top from here on, in hundredths.
    pub(super) fn set_safety_pct(&self, pct: u32) {
        self.safety_pct.store(pct, Ordering::Relaxed);
    }

    /// A block routed here, to each pair it is mapped to. On the router's thread.
    pub(super) fn routed(&self, b: &RoutedBlock<'_>) {
        let pairs = pairs_of(b.map);
        let mut routed = self.routed.lock_ok();
        // (Nothing of it to the others any more.)
        routed.retain(|(tx, pair), _| tx != b.tx || pairs.contains(pair));
        let header = &b.audio.header;
        let at = self.clock.came(b.audio.received);
        for pair in pairs {
            let [left, right] = pair_sides(&b.audio.channels, b.map, pair);
            let source = routed
                .entry((b.tx.to_owned(), pair))
                .or_insert_with(|| self.source());
            source.over(b.audio.trip);
            source.arrived(
                b.audio.account.as_ref(),
                header.sample_rate,
                Some(header.timestamp),
                [&left, &right],
                &at,
            );
        }
    }

    /// The sender `tx` was connected to (again): it may be another program by now.
    pub(super) fn routed_connected(&self, tx: &str) {
        for ((from, _), source) in self.routed.lock_ok().iter_mut() {
            if from == tx {
                source.connected();
            }
        }
    }

    /// The sender `tx` is gone.
    pub(super) fn routed_gone(&self, tx: &str) {
        self.routed.lock_ok().retain(|(from, _), _| from != tx);
    }

    /// How the sound of the sender `tx` is played, for the routing matrix: of the pairs it
    /// goes to, the one that does worst. `None` while nothing of it came. (The delay is the
    /// wait of the program's mix, which is every source's, and no less than this one needs.)
    pub(super) fn playout(&self, tx: &str) -> Option<RoutePlayout> {
        let wait = self.figures.lock_ok().0.wait_ns;
        let routed = self.routed.lock_ok();
        let taps = routed.iter().filter(|((from, _), _)| from == tx);
        let of = |source: &SourceIn| {
            let tap = source.tap();
            let needs = tap.needs().total_ns();
            let count = |n: &AtomicU64| n.load(Ordering::Relaxed);
            let missing = count(&tap.faults.missing);
            let faded_out = count(&tap.faults.faded_out);
            RoutePlayout {
                mode: DelayMode::Auto,
                delay_ms: wait.max(needs) as f64 / 1e6,
                needs_ms: needs as f64 / 1e6,
                missing_samples: missing,
                concealed: count(&tap.faults.concealed) + faded_out,
                concealed_ms: length_ns(missing as i64, self.rate) as f64 / 1e6,
                faded_out,
                ..RoutePlayout::default()
            }
        };
        taps.map(|(_, source)| of(source))
            .max_by(|a, b| (a.missing_samples).cmp(&b.missing_samples))
    }

    /// How late the sound routed to `pair` is, ms, by what its senders `said` ([`pair_late`]),
    /// each taken as its sound is placed here.
    pub(super) fn late_of(&self, routes: &[Route], said: &DeskLate, pair: usize) -> f32 {
        pair_late(routes, said, pair, |tx| {
            let routed = self.routed.lock_ok();
            let source = routed.get(&(tx.to_owned(), pair));
            source.is_some_and(|source| source.tap().by_arrival())
        })
    }

    /// Where the sound routed to `pair` is read, a tap for each sender.
    fn routed_taps(&self, pair: usize) -> Vec<Arc<Tap>> {
        let routed = self.routed.lock_ok();
        let there = routed.iter().filter(|((_, p), _)| *p == pair);
        there.map(|(_, source)| source.tap()).collect()
    }

    /// What it takes to hand something to the sound thread.
    fn hand(&self) -> Hand<'_> {
        Hand {
            orders: &self.orders,
            ids: &self.ids,
            rate: self.rate,
            settings: &self.settings,
        }
    }

    /// One more mix beside the program's, for `who`. `None` when there is no place for it
    /// now.
    fn open(&self, who: Who) -> Option<Told> {
        let mut sides = self.sides.lock_ok();
        if sides.len() >= MOST_SIDES {
            return None;
        }
        let id = self.side_ids.fetch_add(1, Ordering::Relaxed);
        let settings = TimedSettings {
            kept_ns: self.settings.side_kept_ns,
            ..self.settings
        };
        let (mix, sound) = TimedMix::new(self.rate, settings);
        // (Known to the sender before the first of it is there.)
        sides.push(Arc::new(SideOut {
            id,
            who,
            sound,
            left_out: AtomicU64::new(0),
        }));
        if !self.hand().ask(Ask::Open(id, Box::new(mix))) {
            sides.pop();
            return None;
        }
        Some(Told::new(id))
    }

    /// The mix `id` beside the program's let go. False when it couldn't be asked now.
    fn close(&self, id: u64) -> bool {
        let asked = self.hand().ask(Ask::Close(id));
        if asked {
            self.sides.lock_ok().retain(|s| s.id != id);
        }
        asked
    }

    /// `left_out` sources had no voice in the plan of the mix `id`.
    fn note_left_out(&self, id: u64, left_out: usize) {
        let left_out = left_out as u64;
        if id == PROGRAM {
            self.left_out.store(left_out, Ordering::Relaxed);
        } else if let Some(side) = self.sides.lock_ok().iter().find(|s| s.id == id) {
            side.left_out.store(left_out, Ordering::Relaxed);
        }
    }

    /// Where a sound card opened now brings its blocks (their rate, left and right).
    #[cfg(feature = "card")]
    pub(super) fn card_in(this: &Arc<Timed>) -> crate::card::Takes {
        // (No network has a part in it: always as long as its blocks have shown to need.)
        let source = SourceIn::new(this.rate, this.settings).sharing(this.safety_pct.clone());
        let (timed, mut source) = (this.clone(), source.excused_by(this.still.clone()));
        Box::new(move |rate, sides| {
            let sides = [&sides[0][..], &sides[1][..]];
            if source.arrived(None, rate, None, sides, &timed.clock.now()) {
                *timed.card.lock_ok() = Some(source.tap());
            }
        })
    }

    /// How each source's clock is taken, for the state: the `inputs`' own sound, and what
    /// is routed here, each sender once.
    fn sources(&self, inputs: &BTreeMap<u32, Arc<Slot>>) -> Vec<Value> {
        let mut out = Vec::new();
        for (id, slot) in inputs {
            let tap = slot.sound.tap.lock_ok().clone();
            let Some(trusted) = tap.and_then(|t| t.trusted()) else {
                continue;
            };
            let source = match slot.source() {
                Source::Network(name) => Some(name.clone()),
                _ => None,
            };
            let label = slot.label.lock_ok().clone();
            let name = (json!({"input": id, "source": source}), label);
            out.push(clock_json(name, &trusted));
        }
        let mut told = None;
        for ((tx, _), source) in self.routed.lock_ok().iter() {
            // (In the senders' order: one's pairs follow each other.)
            if told.as_ref() == Some(tx) {
                continue;
            }
            if let Some(trusted) = source.tap().trusted() {
                let label = split_full_name(tx).map_or(tx.as_str(), |(_, name)| name);
                out.push(clock_json(
                    (json!({"source": tx}), label.to_owned()),
                    &trusted,
                ));
                told = Some(tx.clone());
            }
        }
        out
    }

    /// The state's `audio.lane`: how the sounds made here do, the program's being `from`, and
    /// the switcher's inputs `inputs` as their sources.
    pub(super) fn json(&self, from: Value, inputs: &BTreeMap<u32, Arc<Slot>>) -> Value {
        let (f, sides) = self.figures.lock_ok().clone();
        let known: BTreeMap<u64, Arc<SideOut>> = {
            let known = self.sides.lock_ok();
            known.iter().map(|s| (s.id, s.clone())).collect()
        };
        let sides: Vec<Value> = sides
            .iter()
            .filter_map(|(id, f)| {
                let side = known.get(id)?;
                let mut v = going(f, self.rate);
                v["name"] = json!(side.who.name());
                v["voices_left_out"] = json!(side.left_out.load(Ordering::Relaxed));
                Some(v)
            })
            .collect();
        let mut v = going(&f, self.rate);
        v["from"] = from;
        v["unsent"] = json!(self.unsent.load(Ordering::Relaxed));
        v["sent_late"] = json!(self.sent_late.times.load(Ordering::Relaxed));
        let worst = self.sent_late.worst_ns.load(Ordering::Relaxed);
        v["sent_late_worst_ms"] = json!(hundredths(worst as f32 / 1_000_000.0));
        v["voices_left_out"] = json!(self.left_out.load(Ordering::Relaxed));
        v["voices_most"] = json!(MOST_VOICES);
        v["clock"] = self.clock.json();
        v["sides"] = json!(sides);
        v["sources"] = json!(self.sources(inputs));
        v
    }
}

/// How a source's clock is taken, for the state: what names it and its label, and
/// `trusted`.
fn clock_json((mut v, label): (Value, String), trusted: &Trusted) -> Value {
    let ms = |ns: i64| (ns as f64 / 10_000.0).round() / 100.0;
    let off = match trusted.grade {
        Grade::NotBelieved { off_ns } => Some(off_ns),
        Grade::Measured | Grade::Estimated => None,
    };
    v["label"] = json!(label);
    v["clock"] = json!(match trusted.carried {
        true => "carried",
        false => trusted.grade.name(),
    });
    v["clock_off_ms"] = json!(off.map(ms));
    v["clock_looks_right"] = json!(trusted.looks_right);
    v["way_or_clock_ms"] = json!(trusted.way_or_clock_ns.map(ms));
    v["late_least_ms"] = json!(trusted.late_least_ns.map(ms));
    // Blocks whose sound was left out, and those played beside their numbers: no loss.
    v["clock_left_out"] = json!(trusted.left_out);
    v["clock_beside"] = json!(trusted.beside);
    // What its network is waited for, and what it would be by itself.
    v["net_ms"] = json!(ms(trusted.net_ns));
    v["net_learned_ms"] = json!(ms(trusted.net_learned_ns));
    // What is waited on top of all that its path needs.
    v["safety_ms"] = json!(ms(trusted.safety_ns));
    // How often it brought nothing for a while and then all at once: no wait is made for that.
    v["dead_moments"] = json!(trusted.dead.count);
    v["longest_dead_ms"] = json!(trusted.dead.longest_ms());
    // (Set by hand to less than it needs: sound will be missing.)
    if let Some((set, needs)) = too_short_ms(trusted.net_ns, trusted.net_learned_ns) {
        v["wait_set_ms"] = json!(set);
        v["wait_needs_ms"] = json!(needs);
    }
    v["not_heard"] = json!(trusted.not_heard);
    v
}

/// How one mix at `rate` does, for the state.
fn going(f: &Figures, rate: u32) -> Value {
    let ms = |ns: i64| hundredths(ns as f32 / 1_000_000.0);
    let samples = |n: u64| ms(length_ns(n as i64, rate));
    json!({
        "wait_ms": ms(f.wait_ns), "wanted_ms": ms(f.wanted.total_ns()),
        "rises": f.rises, "missing_ms": samples(f.missing),
        "dropped_ms": samples(f.skipped), "starts": f.starts,
        "late_plans": f.late_plans,
        "last_stage": {
            "late_ms": samples(f.last_late as u64), "limited": f.last.limited,
            "limited_ms": samples(f.last.limited_samples),
            "most_db": hundredths(f.last.most_db), "cut": f.last.cut,
        },
    })
}

/// The pairs of the switcher's receiver a block goes to, by its `map` (index in the block,
/// receiver channel).
fn pairs_of(map: &[(usize, u16)]) -> Vec<usize> {
    let to = |pair: usize| map.iter().any(|m| usize::from(m.1) / 2 == pair);
    (0..FEED_CHANNELS / 2).filter(|&pair| to(pair)).collect()
}

/// Both sides of what goes to `pair`: the channels mapped there, added.
fn pair_sides(channels: &[Vec<f32>], map: &[(usize, u16)], pair: usize) -> [Vec<f32>; 2] {
    let len = channels.first().map_or(0, Vec::len);
    [0, 1].map(|side| {
        let mut x = vec![0f32; len];
        for (from, _) in map.iter().filter(|m| usize::from(m.1) == 2 * pair + side) {
            let from = channels.get(*from).into_iter().flatten();
            for (to, v) in x.iter_mut().zip(from) {
                *to += *v;
            }
        }
        x
    })
}

/// The sound thread: the program's sound and those beside it made as the time of each block
/// comes, until the switcher stops.
pub(super) fn make_sound(sh: &Shared, t: &Timed) {
    idn_common::rt::sound_thread(idn_common::rt::Ask::MayWait);
    // (What noise suppression makes once for each thread that runs it: a setting may turn it
    // on in any block.)
    idn_dsp::denoise::ready_this_thread();
    let (mut mixes, orders) = (t.mix.lock_ok(), t.orders_rx.lock_ok());
    let mut follow = t.follow.lock_ok();
    while !sh.stop.load(Ordering::Relaxed) {
        while let Ok(ask) = orders.try_recv() {
            mixes.ask(ask);
        }
        let now = follow.read(read_clock());
        t.still.called(now, LOOKS_NS);
        let wait = mixes.step(now, INNER, |id, g| {
            if t.given.try_send((id, g)).is_err() {
                t.unsent.fetch_add(1, Ordering::Relaxed);
            }
        });
        while let Some(gone) = mixes.take_gone() {
            if let Err(e) = t.gone.try_send(gone) {
                use std::sync::mpsc::TrySendError::{Disconnected, Full};
                let (Full(gone) | Disconnected(gone)) = e;
                mixes.put_gone(gone);
                break;
            }
        }
        if let Some(mut f) = t.figures.try_lock_ok() {
            let (program, sides) = &mut *f;
            *program = mixes.figures();
            mixes.side_figures(sides);
        }
        let ns = wait.clamp(NAP_NS, LOOKS_NS);
        std::thread::sleep(Duration::from_nanos(ns as u64));
    }
}

/// The routes to the switcher's receiver.
fn routes_of(sh: &Shared) -> Vec<Route> {
    let receiver = sh.routing.receiver.lock_ok();
    receiver.as_ref().map(|rx| rx.routes()).unwrap_or_default()
}

/// One part of the program's sound: how long after it was taken it is placed, in samples,
/// and its level.
#[derive(Clone, Copy)]
struct Heard {
    part: Part,
    delay: i64,
    level: f32,
}

/// Where the program's sound comes from, by its settings alone.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Takes {
    /// What is routed to its pair.
    Routed,
    Card,
    /// An input's (a scene's inputs') own; `None`: silence.
    Input(Option<u32>),
}

/// The program's sound while `audio` is its source, `program` the input on air and
/// `routed`: what is routed to its pair is taken ([`program_takes_routed`]).
fn chosen(audio: &AudioSource, routed: bool, program: Option<u32>) -> Takes {
    match audio {
        _ if routed => Takes::Routed,
        AudioSource::None | AudioSource::Routed => Takes::Input(None),
        AudioSource::Card { .. } => Takes::Card,
        AudioSource::Input(id) => Takes::Input(Some(*id)),
        AudioSource::FollowProgram => Takes::Input(program),
    }
}

/// Whether anything is routed to `pair` of the switcher's receiver.
fn fed(routes: &[Route], pair: usize) -> bool {
    routes.iter().any(|r| usize::from(r.ch) / 2 == pair)
}

/// How old the picture of `slot` stamped `picture` is as a frame is `due` (on the timeline),
/// 100 ns, by its sound's own numbers.
fn age_of(slot: &Slot, picture: i64, due: i64) -> Option<i64> {
    (picture != 0)
        .then(|| slot.sound.tap.lock_ok().as_ref()?.on_timeline(picture))
        .flatten()
        .map(|at| due - at)
        .filter(|age| (AGE_LEAST..=AGE_MOST).contains(age))
}

/// A picture's age (100 ns) in samples: one from the time to come has none.
fn in_samples(age: i64, rate: u32) -> i64 {
    age.max(0) * i64::from(rate) / 10_000_000
}

/// Where the inputs' sound is placed, after it was taken: with the lead's picture, `age` old
/// (`None`: not known), it having been placed `was` so far. While something is `sounding`, a
/// change of no more than `near` moves nothing. A lead not known yet (`same`: the one from
/// before) is taken to be a `frame` old. All in samples.
fn shift_of(
    age: Option<i64>,
    (was, same): (i64, bool),
    (sounding, near): (bool, i64),
    frame: i64,
) -> i64 {
    match age {
        Some(age) if sounding && (age - was).abs() <= near => was,
        Some(age) => age,
        None if same => was,
        None => frame,
    }
}

/// What a frame's plan says beside its voices.
struct Levels {
    gain_db: f32,
    /// How far it is faded to black, 0 to 1.
    ftb: f32,
    clean: bool,
    /// How long after they are due the pictures leave.
    pictures_ns: i64,
}

/// The plan of the frame due at place `at` (`frame` samples long at `rate`), no voice named
/// yet: sources crossfade in a part of it, the level gets where it goes by the next.
fn frame_plan(at: SampleNo, rate: u32, frame: i64, l: &Levels) -> Plan {
    Plan {
        fade: (rate / FADE_PART).max(1),
        gain: 10f32.powf(l.gain_db / 20.0) * (1.0 - l.ftb),
        gain_over: frame.max(1) as u32,
        clean: l.clean,
        pictures_ns: l.pictures_ns,
        ..Plan::silent(at, INNER)
    }
}

/// What a mix beside the program's is to be from this frame on.
struct Side {
    heard: Vec<Placed>,
    gain_db: f32,
    mute: bool,
    /// It goes to an output: through the last stage.
    ends: bool,
}

impl Side {
    /// `heard` as it is.
    fn plain(heard: Vec<Placed>, ends: bool) -> Side {
        Side {
            heard,
            gain_db: 0.0,
            mute: false,
            ends,
        }
    }
}

/// Whether anyone hears the monitor, or looks at its meter.
fn monitor_used(sh: &Shared) -> bool {
    let lately = |at: Option<Instant>| at.is_some_and(|t| t.elapsed() < LISTEN_KEEP);
    let asked = {
        let out = sh.monitor.monitor_out.lock_ok();
        lately(out.listened) || lately(out.metered)
    };
    #[cfg(feature = "card")]
    let card = sh.monitor.monitor_card.lock_ok().is_some();
    #[cfg(not(feature = "card"))]
    let card = false;
    asked || card || sh.monitor.monitor_net.receivers() > 0
}

/// The frame clock's side: what the program's sound and those beside it are made of, said
/// each frame.
pub(super) struct TimedPlan {
    timed: Arc<Timed>,
    /// A frame, in samples.
    frame: i64,
    on_air: OnAir,
    /// The parts on air as last said (kept while something else is waited for).
    heard: Vec<Heard>,
    /// The input the sound of the inputs is placed by, and how old its pictures are when
    /// they are shown, in samples.
    lead: Option<u32>,
    shift: i64,
    /// How old each input's pictures were.
    ages: BTreeMap<u32, Lags>,
    /// How old the lead's are in the scene or shot the program shows, and those of the input
    /// heard with the preview in what that shows.
    in_program: AgeInBus,
    in_preview: AgeInBus,
    /// Where each input's own sound is placed after it was taken, in samples: with its own
    /// picture (recordings).
    own: BTreeMap<u32, i64>,
    /// Where the sound of the preview output is: the input, and with its picture there.
    previewed: Option<(u32, i64)>,
    /// What the program's mix has been told, and those beside it.
    told: Told,
    sides: BTreeMap<Who, Told>,
    /// The mixes of an earlier run of the frame clock are let go.
    begun: bool,
    /// The suppressors were handed over for the time it is on now.
    clean_sent: bool,
    /// The longest wait for a new source, ms.
    wait_ms: f32,
}

impl TimedPlan {
    /// For frames of `period`.
    pub(super) fn new(timed: Arc<Timed>, period: Duration) -> TimedPlan {
        let frame = samples_up(period.as_nanos() as i64, timed.rate);
        // (Those of a run before: this one knows only its own.)
        timed.sides.lock_ok().clear();
        TimedPlan {
            timed,
            frame,
            on_air: OnAir::default(),
            heard: Vec::new(),
            lead: None,
            shift: frame,
            ages: BTreeMap::new(),
            in_program: AgeInBus::default(),
            in_preview: AgeInBus::default(),
            own: BTreeMap::new(),
            previewed: None,
            told: Told::new(PROGRAM),
            sides: BTreeMap::new(),
            begun: false,
            clean_sent: false,
            wait_ms: sound_wait_ms(),
        }
    }

    /// Milliseconds as samples.
    fn samples(&self, ms: f32) -> i64 {
        (f64::from(ms) * f64::from(self.timed.rate) / 1000.0).round() as i64
    }

    /// How long after it was taken a sound lined up so is placed, its picture being `shift`
    /// old. (What a desk's lateness leaves over is placed that much earlier: with its
    /// picture all the same.)
    fn placed(&self, shift: i64, l: LinedUp) -> i64 {
        shift + self.samples(l.held_ms - l.short_ms)
    }

    /// Where a part's sound is read.
    fn taps(&self, part: Part, inputs: &BTreeMap<u32, Arc<Slot>>) -> Vec<Arc<Tap>> {
        match part {
            Part::Input(id) => inputs
                .get(&id)
                .and_then(|slot| slot.sound.tap.lock_ok().clone())
                .into_iter()
                .collect(),
            Part::Routed => self.timed.routed_taps(0),
            Part::Card => self.timed.card.lock_ok().clone().into_iter().collect(),
        }
    }

    /// Whether `tap`'s sound, placed `delay` after it was taken, has been there for `ms` at
    /// place `at`.
    fn there(&self, tap: &Tap, delay: i64, at: SampleNo, ms: f32) -> bool {
        let needs = samples_up(tap.needs().total_ns(), self.timed.rate);
        tap.has(at - delay.max(needs) - self.samples(ms) - 64)
    }

    /// The frame due at `due`, its pictures as late as `delays` says: what is heard from its
    /// first sample on, in the program and beside it, to the sound thread.
    pub(super) fn plan(
        &mut self,
        sh: &Shared,
        s: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        delays: &Delays,
        due: Instant,
    ) {
        while let Ok(gone) = self.timed.gone_rx.lock_ok().try_recv() {
            drop(gone);
        }
        let timed = self.timed.clone();
        let (by, rate) = (timed.hand(), timed.rate);
        // (The moment it was due at, by one reading: what passes until the plan is made is no
        // part of it.)
        let due = timed.clock.at(mono_of(due)).now;
        let here = Instant::now();
        let at = sample_at(due, rate);
        let due = (due / 100) as i64;
        self.note_ages(inputs, delays, due);
        self.decide(sh, s, inputs, scene_defs, (at, delays, due));
        self.note_previewed(s, inputs, scene_defs, (delays, due));
        // Its suppressors first: made here, where memory may be taken.
        if !s.audio_denoise {
            self.clean_sent = false;
        } else if !self.clean_sent {
            let nets = Box::new([RateDenoiser::new(rate), RateDenoiser::new(rate)]);
            self.clean_sent = by.ask(Ask::Do(PROGRAM, Order::Nets(nets)));
        }
        let levels = Levels {
            gain_db: s.gain_db,
            ftb: s.ftb_level,
            clean: s.audio_denoise,
            pictures_ns: delays.leaves().as_nanos() as i64,
        };
        let mut heard = Vec::new();
        for h in &self.heard {
            heard.extend(placed_at(self.taps(h.part, inputs), h.delay, h.level));
        }
        self.told.end_in(&by, Some(s.last_stage));
        let plan = frame_plan(at, rate, self.frame, &levels);
        if let Some(left_out) = self.told.tell(&by, plan, &heard, here) {
            timed.note_left_out(PROGRAM, left_out);
        }
        self.begun = self.begun || by.ask(Ask::CloseAll);
        if self.begun {
            let wanted = self.beside(sh, s, inputs, scene_defs);
            self.tell_sides(wanted, at, s.last_stage, here);
        }
    }

    /// Every mix beside the program's as this frame has it.
    fn beside(
        &self,
        sh: &Shared,
        s: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
    ) -> BTreeMap<Who, Side> {
        let t = &self.timed;
        let program = || placed_at(vec![t.program_tap.clone()], 0, 1.0).collect::<Vec<_>>();
        // An input's own sound, `shift` after it was taken and held back by its delays.
        let own = |id: u32, shift: i64| -> Vec<Placed> {
            let Some(slot) = inputs.get(&id) else {
                return Vec::new();
            };
            let delay = self.placed(shift, input_lined_up(slot));
            placed_at(self.taps(Part::Input(id), inputs), delay, 1.0).collect()
        };
        let shift = |id: u32, or: i64| self.own.get(&id).copied().unwrap_or(or);
        let mut wanted = BTreeMap::new();
        // The monitor (§S.24): the inputs heard instead of the stream as soon as they come.
        let m = &s.monitor;
        if monitor_used(sh) {
            let alone = if !m.solo.is_empty() {
                Some(soloed(&m.solo, scene_defs, inputs))
            } else if m.preview {
                let of = |p| sound_of(p, scene_defs, inputs);
                let heard = s.preview.map(of).unwrap_or_default();
                Some(heard.into_iter().map(|h| h.0).collect())
            } else {
                None
            };
            let heard = match alone {
                Some(ids) => ids.into_iter().flat_map(|id| own(id, 0)).collect(),
                None => program(),
            };
            let side = Side {
                gain_db: m.volume_db,
                mute: m.mute,
                ..Side::plain(heard, true)
            };
            wanted.insert(Who::Monitor, side);
        }
        // The preview output (§S.25): its scene's loudest input's, while anyone receives it.
        if sh
            .outs
            .preview_out
            .as_ref()
            .is_some_and(|o| o.receivers() > 0)
            && let Some((id, shift)) = self.previewed
        {
            let heard = own(id, shift);
            wanted.insert(Who::Preview, Side::plain(heard, true));
        }
        // The mixes: the program's sound, or what is routed to their own pair (§S.26).
        let routes = routes_of(sh);
        let said = sh.routing.desk_late.lock_ok().clone();
        for (&id, mix) in &s.mixes {
            let pair = mix.slot + 1;
            let heard = if fed(&routes, pair) {
                let held = LinedUp::of(s.delay_ms, t.late_of(&routes, &said, pair));
                let delay = self.placed(self.frame, held);
                placed_at(t.routed_taps(pair), delay, 1.0).collect()
            } else {
                program()
            };
            wanted.insert(Who::Mix(id), Side::plain(heard, true));
        }
        // An input recorded on its own, once it has sound.
        for (&id, slot) in inputs {
            let who = Who::Iso(id);
            if slot.rec.iso.lock_ok().is_empty() {
                continue;
            }
            let heard = own(id, shift(id, self.frame));
            if !heard.is_empty() || self.sides.contains_key(&who) {
                wanted.insert(who, Side::plain(heard, false));
            }
        }
        // The sound-track recordings: the program's sound, then each input's.
        let recorded: Vec<(u64, Vec<u32>)> = {
            let regs = sh.sound.tracks.lock_ok();
            regs.iter().map(|r| (r.id, r.inputs.clone())).collect()
        };
        for (rec, ids) in recorded {
            let of = ids.len() + 1;
            let track = |n| Who::Track { rec, n, of };
            wanted.insert(track(0), Side::plain(program(), false));
            for (n, id) in ids.into_iter().enumerate() {
                // (Without pictures to go by: as the program's lead input.)
                let heard = own(id, shift(id, self.shift));
                wanted.insert(track(n + 1), Side::plain(heard, false));
            }
        }
        wanted
    }

    /// The mixes beside the program's told what they are from place `at` on: those not
    /// `wanted` any more let go, new ones made.
    fn tell_sides(
        &mut self,
        wanted: BTreeMap<Who, Side>,
        at: SampleNo,
        last: LastStage,
        here: Instant,
    ) {
        let timed = &self.timed;
        let by = timed.hand();
        // (One that couldn't be let go now is with the next frame.)
        self.sides
            .retain(|who, told| wanted.contains_key(who) || !timed.close(told.to()));
        for (who, side) in wanted {
            if let std::collections::btree_map::Entry::Vacant(place) = self.sides.entry(who) {
                let Some(told) = timed.open(who) else {
                    continue;
                };
                place.insert(told);
            }
            let Some(told) = self.sides.get_mut(&who) else {
                continue;
            };
            let levels = Levels {
                gain_db: side.gain_db,
                ftb: 0.0,
                clean: false,
                pictures_ns: 0,
            };
            let mut plan = frame_plan(at, timed.rate, self.frame, &levels);
            if side.mute {
                plan.gain = 0.0;
            }
            told.end_in(&by, side.ends.then_some(last));
            if let Some(left_out) = told.tell(&by, plan, &side.heard, here) {
                timed.note_left_out(told.to(), left_out);
            }
        }
    }

    /// How old input `id`'s pictures are in `bus` as this frame is `due`, 100 ns: its own, or
    /// those in the scene or shot shown there, where these are others.
    fn age_in(
        &mut self,
        bus: Bus,
        id: u32,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        (delays, due): (&Delays, i64),
    ) -> Option<i64> {
        let own = self.ages.get(&id).and_then(Lags::middle);
        let there = match bus {
            Bus::Program => &mut self.in_program,
            Bus::Preview => &mut self.in_preview,
        };
        let Some((shown, picture)) = delays.in_bus(bus, id) else {
            *there = AgeInBus::default();
            return own;
        };
        let age = inputs.get(&id).and_then(|slot| age_of(slot, picture, due));
        there.add((id, shown), picture, age).or(own)
    }

    /// Where the sound of the preview output is: with its loudest input's picture there.
    fn note_previewed(
        &mut self,
        s: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        now: (&Delays, i64),
    ) {
        let heard = s.preview.map(|p| sound_of(p, scene_defs, inputs));
        let id = heard.and_then(|h| h.first().map(|h| h.0));
        self.previewed = id.map(|id| {
            let age = self.age_in(Bus::Preview, id, inputs, now);
            let age = age.map(|age| in_samples(age, self.timed.rate));
            let was = self.previewed.filter(|p| p.0 == id).map(|p| p.1);
            (id, steady(was, age, self.near()).unwrap_or(self.frame))
        });
    }

    /// How old each input's picture is as this frame is `due` (on the timeline, 100 ns), by
    /// its sound's own numbers.
    fn note_ages(&mut self, inputs: &BTreeMap<u32, Arc<Slot>>, delays: &Delays, due: i64) {
        let (rate, near) = (self.timed.rate, self.near());
        self.own.retain(|id, _| inputs.contains_key(id));
        self.ages.retain(|id, _| inputs.contains_key(id));
        for (&id, slot) in inputs {
            let picture = delays.time(id);
            let age = age_of(slot, picture, due);
            let ages = self.ages.entry(id).or_default();
            ages.add(picture, age);
            let age = ages.middle().map(|age| in_samples(age, rate));
            if let Some(place) = steady(self.own.get(&id).copied(), age, near) {
                self.own.insert(id, place);
            }
        }
    }

    /// How far a sound's place may be off before it is moved, in samples.
    fn near(&self) -> i64 {
        samples_up(self.timed.settings.near_ns, self.timed.rate)
    }

    /// What is on air from place `at` on: a new source taken once its sound has been there for
    /// a moment.
    fn decide(
        &mut self,
        sh: &Shared,
        s: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        (at, delays, due): (SampleNo, &Delays, i64),
    ) {
        let rate = self.timed.rate;
        let routes = routes_of(sh);
        let program_routed = program_takes_routed(s, &routes);
        let source = chosen(&s.audio, program_routed, s.program);
        let from = match source {
            Takes::Input(Some(id)) => sound_of(id, scene_defs, inputs),
            _ => Vec::new(),
        };
        let sounding = self
            .told
            .hears()
            .any(|(tap, delay)| self.there(tap, delay, at, 0.0));
        // Where the inputs' sound is placed: with the lead's picture. While something is
        // heard, a small change of its age moves nothing.
        let lead = lead_of(self.lead, &from, |id| from.iter().any(|h| h.0 == id));
        let age = lead
            .and_then(|id| self.age_in(Bus::Program, id, inputs, (delays, due)))
            .map(|age| in_samples(age, rate));
        let was = (self.shift, lead == self.lead);
        let shift = shift_of(age, was, (sounding, self.near()), self.frame);
        // (Sound without pictures of its own: a frame after it was taken, whatever is shown.)
        let alone = |held: LinedUp| Heard {
            part: Part::Routed,
            delay: self.placed(self.frame, held),
            level: 1.0,
        };
        let coming: Vec<Heard> = match source {
            Takes::Routed => {
                let said = sh.routing.desk_late.lock_ok().clone();
                let late = self.timed.late_of(&routes, &said, 0);
                vec![alone(LinedUp::of(s.delay_ms, late))]
            }
            Takes::Card => vec![Heard {
                part: Part::Card,
                ..alone(LinedUp::of(s.delay_ms, 0.0))
            }],
            Takes::Input(_) => from
                .iter()
                .map(|&(id, level)| Heard {
                    part: Part::Input(id),
                    delay: self.placed(shift, input_lined_up(&inputs[&id])),
                    level,
                })
                .collect(),
        };
        let comes = |p: Part| match p {
            Part::Input(id) => inputs.get(&id).is_some_and(|slot| brings_sound(slot)),
            Part::Routed => program_sender(&routes).is_some(),
            Part::Card => true,
        };
        let ready: Vec<Part> = coming
            .iter()
            .filter(|h| {
                let taps = self.taps(h.part, inputs);
                !comes(h.part)
                    || taps
                        .iter()
                        .any(|tap| self.there(tap, h.delay, at, SETTLED_MS))
            })
            .map(|h| h.part)
            .collect();
        let ms = |samples: i64| samples as f32 * 1000.0 / rate.max(1) as f32;
        let most_ms = match self.wait_ms {
            0.0 => 0.0,
            wait => wait + coming.iter().map(|h| ms(h.delay)).fold(0.0, f32::max),
        };
        let want: Vec<Part> = coming.iter().map(|h| h.part).collect();
        let frame_ms = ms(self.frame);
        self.on_air
            .step(&want, (frame_ms, most_ms), sounding, |p| ready.contains(&p));
        // (While the sound goes to another source, what plays keeps its place and level.)
        if !self.on_air.waits() {
            (self.heard, self.lead, self.shift) = (coming, lead, shift);
        }
        *sh.sound.heard.lock_ok() = from;
        #[cfg(feature = "card")]
        sh.sound
            .card_on_air
            .store(self.on_air.has(Part::Card), Ordering::Relaxed);
    }
}

/// Each of `taps` heard at one delay and level.
fn placed_at(taps: Vec<Arc<Tap>>, delay: i64, level: f32) -> impl Iterator<Item = Placed> {
    taps.into_iter()
        .map(move |tap| Placed { tap, delay, level })
}

#[cfg(test)]
mod paths;

#[cfg(test)]
mod tests {
    use super::super::timed_clock::Moment;
    use super::*;
    use idn_sound::dead::DeadMoments;
    use idn_sound::time::{Account, start_of};

    const RATE: u32 = 48_000;

    /// A source's state says where the wait for its network is set too short, with what is
    /// waited and what it needs, and nothing of it where it is enough.
    #[test]
    fn a_wait_set_too_short_is_in_a_sources_state() {
        let of = |net_ns: i64, net_learned_ns: i64| {
            let trusted = Trusted {
                grade: Grade::Measured,
                late_least_ns: None,
                way_or_clock_ns: None,
                left_out: 3,
                beside: 329,
                net_ns,
                net_learned_ns,
                safety_ns: 1_150_000,
                dead: DeadMoments {
                    count: 2,
                    longest_ns: 701_500_000,
                },
                carried: false,
                looks_right: false,
                not_heard: false,
            };
            clock_json((json!({"source": "CAM (1)"}), "Cam".into()), &trusted)
        };
        let short = of(5_000_000, 18_000_000);
        assert_eq!(short["safety_ms"], json!(1.15));
        assert_eq!(
            (&short["wait_set_ms"], &short["wait_needs_ms"]),
            (&json!(5.0), &json!(18.0))
        );
        assert_eq!(
            (&short["dead_moments"], &short["longest_dead_ms"]),
            (&json!(2), &json!(701.5))
        );
        // (What was lost is told apart from what was only placed by something else.)
        assert_eq!(
            (&short["clock_left_out"], &short["clock_beside"]),
            (&json!(3), &json!(329))
        );
        let enough = of(18_000_000, 18_000_000);
        assert!(enough.get("wait_set_ms").is_none() && enough.get("wait_needs_ms").is_none());
    }

    fn levels(gain_db: f32, ftb: f32) -> Levels {
        Levels {
            gain_db,
            ftb,
            clean: false,
            pictures_ns: 0,
        }
    }

    /// A camera on this machine's clock, its sound at one level: blocks of a frame's length,
    /// each some milliseconds late on the network, the same `late_ms` over and over.
    struct Camera {
        id: u32,
        rx: SourceIn,
        level: f32,
        next: SampleNo,
        late_ms: [i64; 5],
        sent: usize,
    }

    impl Camera {
        /// What has arrived by `at` goes to its input's `slot`, as the input's thread does it,
        /// the time of its picture too.
        fn until(&mut self, at: &Moment, slot: &Slot) {
            loop {
                let late = Ns::from(self.late_ms[self.sent % 5]) * 1_000_000;
                if start_of(self.next + 1_600, RATE) + late > at.now {
                    return;
                }
                let account = at.outer(Account::taken(self.next, RATE, INNER));
                let stamp = (account.taken_at() / 100) as i64;
                let x = [self.level; 1_600];
                let sides: [&[f32]; 2] = [&x, &x];
                let fresh = (self.rx).arrived(Some(&account), RATE, Some(stamp), sides, at);
                if fresh {
                    *slot.sound.tap.lock_ok() = Some(self.rx.tap());
                }
                let came = idn_open_protocol::ptp::mono_ns();
                slot.sound.came_mono.store(came, Ordering::Relaxed);
                slot.pics.store.lock_ok().set_time(stamp);
                self.next += 1_600;
                self.sent += 1;
            }
        }

        /// Samples of it that were not there in time.
        fn missing(&self) -> u64 {
            self.rx.tap().faults.missing.load(Ordering::Relaxed)
        }
    }

    /// The program cut from one input to another, by the frame clock's own plans on time given
    /// by hand: the old one is heard up to the frame's own place, then both change over in the
    /// same 10 ms with no step and no dip, and nothing is missing of either. The two differ in
    /// when their blocks come, how late, and how old their pictures are.
    #[test]
    fn a_cut_between_two_inputs_leaves_no_gap() {
        // (Its inputs and its state alone are used: its own frame clock knows nothing of the
        // sound here.)
        let sw = Switcher::start(SwitcherConfig {
            name: "CutWithoutAGap".into(),
            width: 320,
            height: 180,
            fps: (30, 1),
            mdns: Some(false),
            gpu: false,
            ..Default::default()
        })
        .unwrap();
        let t = Arc::new(Timed::new(RATE));
        let period = Duration::from_nanos(33_333_333);
        let mut p = TimedPlan::new(t.clone(), period);
        let start = Instant::now();
        let mono = mono_of(start);
        let place = |after: Duration| {
            let at = t.clock.at(mono + after.as_nanos() as i64);
            sample_at(at.now, RATE)
        };
        let zero = place(Duration::ZERO);
        let mut cameras = [
            ("First", 0.5, 240, [0, 2, 1, 0, 1]),
            ("Second", 0.2, 816, [0, 7, 3, 12, 1]),
        ]
        .map(|(name, level, phase, late_ms)| Camera {
            id: sw
                .add_input(name, Source::Colour(Ycc::from_rgb(90, 90, 90)))
                .unwrap(),
            rx: t.source(),
            level,
            next: zero + phase,
            late_ms,
            sent: 0,
        });
        let inputs = sw.shared.inputs.lock_ok().clone();
        let mut state = sw.shared.state.lock_ok().clone();
        state.program = Some(cameras[0].id);
        state.audio = AudioSource::FollowProgram;
        // (The last stage has tests of its own.)
        state.last_stage.on = false;
        // Four seconds to learn the paths, then a cut every half second.
        let (first_cut, apart, last) = (120u32, 15, 210);
        let mut frame = 0u32;
        let (mut cuts, mut missing) = (Vec::new(), 0u64);
        let (mut began, mut sound) = (None::<SampleNo>, Vec::<f32>::new());
        for half_ms in 1u32.. {
            let now = Duration::from_micros(500) * half_ms;
            let at = t.clock.at(mono + now.as_nanos() as i64);
            for c in &mut cameras {
                c.until(&at, &inputs[&c.id]);
            }
            let due = period * frame;
            if due <= now {
                if frame == last {
                    break;
                }
                if frame >= first_cut && frame.is_multiple_of(apart) {
                    if cuts.is_empty() {
                        missing = cameras.iter().map(Camera::missing).sum();
                    }
                    let from = cuts.len() % 2;
                    state.program = Some(cameras[1 - from].id);
                    cuts.push((place(due), cameras[from].level, cameras[1 - from].level));
                }
                let none = BTreeMap::new();
                let pictures = Pictures::now(&inputs);
                let buses = [state.program, None];
                let delays = Delays::of(&pictures, Duration::ZERO, buses, |_| MadeOf::ThisFrame);
                p.plan(&sw.shared, &state, &inputs, &none, &delays, start + due);
                frame += 1;
            }
            let mut mix = t.mix.lock_ok();
            let orders = t.orders_rx.lock_ok();
            while let Ok(ask) = orders.try_recv() {
                mix.ask(ask);
            }
            mix.step(at.now, INNER, |id, g| {
                let next = *began.get_or_insert(g.account.first) + sound.len() as i64;
                assert_eq!(
                    (id, g.account.first),
                    (PROGRAM, next),
                    "a hole in the numbers"
                );
                let mut x = vec![0.0; g.len];
                assert!(t.program[0].read(g.account.first, &mut x).whole());
                sound.extend(x);
            });
            while mix.take_gone().is_some() {}
        }
        let began = began.unwrap();
        let heard = |place: SampleNo| sound[(place - began) as usize];
        assert_eq!(cuts.len(), 6);
        for (n, &(cut, old, new)) in cuts.iter().enumerate() {
            // (The place to some samples: it is where two readings of the clocks put it.)
            let (before, after) = (heard(cut - 24), heard(cut + 480 + 24));
            assert!((before - old).abs() < 1e-3, "cut {n}: {before} before");
            assert!((after - new).abs() < 1e-3, "cut {n}: {after} after");
        }
        let on = &sound[(cuts[0].0 - 4_800 - began) as usize..];
        assert!(on.iter().all(|v| (0.199..0.501).contains(v)), "a dip");
        let steepest = on.windows(2).map(|w| (w[1] - w[0]).abs());
        let steepest = steepest.fold(0f32, f32::max);
        assert!(steepest < 0.3 / 480.0 * 1.5, "a step of {steepest}");
        let then: u64 = cameras.iter().map(Camera::missing).sum();
        assert_eq!(then, missing, "sound that was not there in time");
    }

    /// A cut to a scene that isn't drawn yet: the program stays with the camera before, and is
    /// heard with it. Its sound changes over in the frame that shows the scene, not at the cut.
    #[test]
    fn the_sound_of_a_scene_comes_with_its_picture() {
        use crate::scene::{Item, ItemSource};
        let (sw, inputs, ids) = taken_out("SoundWithItsScene", (320, 180), |sw| {
            let add = |n| sw.add_input(n, Source::Feed).unwrap();
            vec![add("First"), add("Second"), add("Scene")]
        });
        let [first, second, scene] = ids[..] else {
            panic!("three inputs")
        };
        let half = |x| Item {
            source: ItemSource::Input(second),
            rect: (x, 0.0, 0.5, 1.0),
            ..Default::default()
        };
        let defs = BTreeMap::from([(scene, vec![half(0.0), half(0.5)])]);
        let period = Duration::from_millis(40);
        let mut p = TimedPlan::new(Arc::new(Timed::new(RATE)), period);
        let mut state = sw.shared.state.lock_ok().clone();
        state.audio = AudioSource::FollowProgram;
        let mut on_program = OnProgram::default();
        let start = Instant::now();
        for k in 0..10u32 {
            // (Put on at frame 3, drawn from frame 5 on.)
            state.program = Some(if k < 3 { first } else { scene });
            let has = |id: u32| id != scene || k >= 5;
            let due = start + period * k;
            let at = (due, Duration::from_millis(500));
            let pics = Pictures::pick(&inputs, due, period);
            let said = on_program.said(&state, |bus| bus, |_| true, has, at);
            let buses = [said.program, None];
            let delays = Delays::of(&pics, Duration::ZERO, buses, |_| MadeOf::ThisFrame);
            p.plan(&sw.shared, &said, &inputs, &defs, &delays, due);
            let mut shown = state.clone();
            on_program.hold(&mut shown, state.program, |_| true, has, at);
            let is_scene = shown.program == Some(scene);
            assert_eq!(is_scene, k >= 5, "frame {k}");
            let heard = |id: u32| p.heard.iter().any(|h| h.part == Part::Input(id));
            let both = (heard(first), heard(second));
            assert_eq!(both, (!is_scene, is_scene), "frame {k}");
        }
    }

    /// A frame the clock gets to late is planned for the place it was due at, which is the
    /// moment its picture is stamped with, however late that was.
    #[test]
    fn a_frame_is_planned_for_the_moment_it_was_due() {
        let due: Ns = 1_700_000_000_000_000_000;
        for late_ms in [0, 3, 40, 700] {
            // (The clock last read as the plan is made: that much after the frame was due.)
            let read = due + late_ms * 1_000_000;
            let mono = 5_000_000_000;
            let from = (mono, read, Counts::Site(7));
            let clock = Follow::new(RATE, &TimedSettings::default(), from).shown();
            let then = clock.at(mono - late_ms as i64 * 1_000_000).now;
            assert_eq!(then, due);
            let at = sample_at(then, RATE);
            let plan = frame_plan(at, RATE, 1_600, &levels(0.0, 0.0));
            assert_eq!((plan.at, plan.clock), (at, INNER));
            let off = (start_of(plan.at, RATE) - due).abs();
            assert!(off < 20_833 + 1, "{off} ns off");
        }
    }

    /// The level and the fade to black in one, reached by the next frame; sources crossfade
    /// in 10 ms at any rate; the sound waits for pictures that leave late.
    #[test]
    fn a_plan_says_the_frames_level() {
        let gain = |l: &Levels| frame_plan(0, RATE, 1_600, l).gain;
        assert_eq!(gain(&levels(0.0, 0.0)), 1.0);
        assert!((gain(&levels(-20.0, 0.5)) - 0.05).abs() < 1e-6);
        assert_eq!(gain(&levels(12.0, 1.0)), 0.0);
        let l = Levels {
            clean: true,
            pictures_ns: 33_000_000,
            ..levels(0.0, 0.0)
        };
        let plan = frame_plan(0, 96_000, 3_200, &l);
        assert_eq!((plan.fade, plan.gain_over), (960, 3_200));
        assert_eq!((plan.clean, plan.pictures_ns), (true, 33_000_000));
        assert_eq!(plan.n, 0);
    }

    /// What is routed goes before the program's own source; a source that is routed or a
    /// card with nothing taken of a route is no input.
    #[test]
    fn the_program_takes_what_it_is_set_to() {
        let card = AudioSource::Card {
            device: None,
            first: 0,
        };
        let follow = AudioSource::FollowProgram;
        for audio in [&card, &follow, &AudioSource::Input(3), &AudioSource::None] {
            assert_eq!(chosen(audio, true, Some(1)), Takes::Routed);
        }
        assert_eq!(chosen(&card, false, Some(1)), Takes::Card);
        assert_eq!(chosen(&follow, false, Some(1)), Takes::Input(Some(1)));
        assert_eq!(chosen(&follow, false, None), Takes::Input(None));
        let own = AudioSource::Input(3);
        assert_eq!(chosen(&own, false, Some(1)), Takes::Input(Some(3)));
        for silent in [AudioSource::None, AudioSource::Routed] {
            assert_eq!(chosen(&silent, false, Some(1)), Takes::Input(None));
        }
    }

    /// How a sender's sound is played is told while it is routed here, with what its path
    /// needs; nothing is told of one that isn't there.
    #[test]
    fn a_routed_sender_s_playout_is_told() {
        let t = Timed::new(RATE);
        assert_eq!(t.playout("A (Desk)"), None);
        let (sound, at) = (vec![0.1; 480], t.clock.now());
        let mut source = t.source();
        source.arrived(None, RATE, None, [&sound, &sound], &at);
        source.tap().faults.missing.store(480, Ordering::Relaxed);
        t.routed.lock_ok().insert(("A (Desk)".into(), 0), source);
        let told = t.playout("A (Desk)").unwrap();
        assert!(told.needs_ms > 0.0 && told.delay_ms >= told.needs_ms);
        assert_eq!(told.missing_samples, 480);
        assert!((told.concealed_ms - 10.0).abs() < 0.001);
        t.routed_gone("A (Desk)");
        assert_eq!(t.playout("A (Desk)"), None);
    }

    /// A block goes to each pair it is mapped to, its channels added where two go to one
    /// side; a channel that isn't in the block is silence.
    #[test]
    fn a_routed_block_goes_to_its_pairs() {
        let channels = vec![vec![0.1; 4], vec![0.2; 4], vec![0.4; 4]];
        let most = FEED_CHANNELS as u16;
        let map = [(0, 0), (1, 0), (2, 5), (9, 4), (0, most)];
        assert_eq!(pairs_of(&map), [0, 2]);
        let [left, right] = pair_sides(&channels, &map, 0);
        assert!((left[0] - 0.3).abs() < 1e-6);
        assert_eq!(right, [0.0; 4]);
        let [left, right] = pair_sides(&channels, &map, 2);
        assert_eq!((left, right), (vec![0.0; 4], vec![0.4; 4]));
        let route = |ch| Route {
            ch,
            tx: "A (Desk)".into(),
            tx_ch: 0,
        };
        let routes = [route(0), route(5)];
        assert_eq!([0, 1, 2].map(|p| fed(&routes, p)), [true, false, true]);
    }

    /// The sound goes with the lead's picture: a small change of its age moves nothing while
    /// something is heard, a real one does; an age not known keeps the place it had, a new
    /// lead's is a frame until it is known.
    #[test]
    fn the_inputs_are_placed_with_the_leads_picture() {
        let (frame, near) = (1_600, 240);
        let of = |age, same, sounding| shift_of(age, (2_000, same), (sounding, near), frame);
        assert_eq!(of(Some(2_240), true, true), 2_000);
        assert_eq!(of(Some(2_241), true, true), 2_241);
        assert_eq!(of(Some(2_010), true, false), 2_010);
        assert_eq!(of(None, true, true), 2_000);
        assert_eq!(of(None, false, true), frame);
        assert_eq!(in_samples(10_000_000, RATE), 48_000);
        assert_eq!(in_samples(-5, RATE), 0);
    }

    /// An input's sound goes with its picture, however old that is, held back further by its
    /// delays; what its desk has it late comes off that, and what is left over puts it before
    /// its picture's place.
    #[test]
    fn a_desks_lateness_moves_the_sound_from_its_picture() {
        let timed = Arc::new(Timed::new(RATE));
        let p = TimedPlan::new(timed, Duration::from_millis(40));
        assert_eq!(p.frame, 1_920);
        for shift in [0, 1_680, 14_400] {
            let of = |delay_ms, late_ms| p.placed(shift, LinedUp::of(delay_ms, late_ms)) - shift;
            assert_eq!(of(0, 0.0), 0);
            assert_eq!(of(100, 0.0), 4_800);
            assert_eq!(of(100, 20.0), 3_840);
            assert_eq!(of(0, 20.0), -960);
        }
    }

    /// The same sound of a desk, its numbers on the switcher's clock and on another: by the
    /// numbers the desk's last stage is off its place already, by its arrival it is not. With
    /// what the desk says of it both are heard at one place; without that, the second was heard
    /// later by the last stage.
    #[test]
    fn a_desks_last_stage_is_off_its_sounds_place_on_any_clock() {
        const HERE: Counts = Counts::Site(7);
        const DESK: &str = "A (Desk)";
        let (block, stage) = (256i64, 48i64);
        let zero = 1_000 * i64::from(RATE);
        // (Through nothing once in 960 samples, upwards and slowly.)
        let sound = |n: SampleNo| (n.rem_euclid(960) - 480) as f32 / 480.0;
        let routes = [Route {
            ch: 0,
            tx: DESK.into(),
            tx_ch: 0,
        }];
        let told = parse_late("<idn_late ms=\"0,0\" last=\"1\"/>").unwrap();
        let said = DeskLate::from([(DESK.to_owned(), told)]);
        // Where a moment of it is heard: by its numbers' trust, without and with the last stage.
        let heard = |clock: Counts, ahead: i64| {
            let t = Arc::new(Timed::new(RATE));
            let mut source = t.source();
            for k in 0..1_000 {
                let from = zero + k * block;
                let x: Vec<f32> = (from..from + block).map(|n| sound(n - stage)).collect();
                let added = length_ns(block + stage, RATE) as u32;
                let account = Account::taken(from - stage + ahead, RATE, clock).after(added);
                let at = Moment::plain(start_of(from + block, RATE), HERE);
                source.arrived(Some(&account), RATE, None, [&x, &x], &at);
            }
            let tap = source.tap();
            let grade = tap.trusted().expect("told").grade;
            t.routed.lock_ok().insert((DESK.into(), 0), source);
            let from = zero + 250 * 960;
            let x = tap.left(from, 960).expect("there");
            let up = |w: &[f32]| w[0] <= 0.0 && w[1] > 0.0 && w[1] - w[0] < 0.01;
            let place = from + x.windows(2).position(up).expect("through nothing") as i64;
            let p = TimedPlan::new(t.clone(), Duration::from_millis(40));
            let of = |late_ms| place + p.placed(p.frame, LinedUp::of(100, late_ms));
            (grade, of(0.0), of(t.late_of(&routes, &said, 0)))
        };
        let (grade, before, now) = heard(HERE, 0);
        assert_eq!(
            (grade, now),
            (Grade::Measured, before),
            "nothing more is off"
        );
        let (grade, other_before, other_now) = heard(Counts::Site(99), 1_000_000);
        assert_eq!(grade, Grade::Estimated);
        // (By its arrivals: to some samples.)
        let apart = other_before - before;
        assert!((apart - stage).abs() <= 8, "{apart} samples without it");
        let apart = other_now - now;
        assert!(apart.abs() <= 8, "{apart} samples apart");
    }

    /// A stretch handed on later than allowed is counted; the worst is known either way.
    #[test]
    fn late_sends_are_counted() {
        let late = SentLate::default();
        for ms in [-3, 4, 10, 25, 11] {
            late.note(Ns::from(ms) * 1_000_000, 10_000_000);
        }
        assert_eq!(late.times.load(Ordering::Relaxed), 2);
        assert_eq!(late.worst_ns.load(Ordering::Relaxed), 25_000_000);
    }
}
