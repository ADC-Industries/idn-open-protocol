//! A receiver in pretend time: sources that send tones, a card that asks for blocks, and
//! what it is given compared with what each source sent the delay ago.

use super::*;
use idn_sound::counted::Counted;

const RATE: u32 = 48_000;
/// A source's block and the card's: 5 ms.
const BLOCK: usize = 240;
const BLOCK_NS: i64 = 5_000_000;
const MS: i64 = 1_000_000;
/// How long after a call its block is heard.
const LATENCY_NS: i64 = 5 * MS;
/// When everything begins, and the number of the sample taken then.
const START_S: i64 = 1_000;
/// (None that a count of samples may be given: those are small.)
const CLOCK: Clock = Clock::Own(0x7E57_0000);

fn tone(hz: f64, sample: i64) -> f32 {
    let t = sample as f64 / f64::from(RATE);
    (0.25 * (std::f64::consts::TAU * hz * t).sin()) as f32
}

/// A source of two channels, a tone on each, whose blocks come 1 ms late.
struct Feed {
    name: &'static str,
    hz: [f64; 2],
    map: Vec<(usize, u16)>,
    mode: DelayMode,
    /// The next block, and the last it sends.
    next: i64,
    last: i64,
    /// Blocks that come later than that, by this much. (Those behind them wait.)
    late: Vec<i64>,
    late_ns: i64,
    before: Ns,
    /// Its numbers are this much too old before its block of that number.
    wrong_ns: i64,
    wrong_until: i64,
    /// Only these of its channels, by their numbers, are in its blocks. (`None`: the two.)
    numbers: Option<Vec<u16>>,
    /// Its blocks come without numbers, and are counted here.
    counted: Option<Counted>,
}

/// The tones of the channels of a [`Feed`] that says which its blocks hold.
const TONES: [f64; 3] = [440.0, 700.0, 1_000.0];

impl Feed {
    fn new(name: &'static str, mode: DelayMode) -> Self {
        Self {
            name,
            hz: [440.0, 700.0],
            map: vec![(0, 0)],
            mode,
            next: 0,
            last: i64::MAX,
            late: Vec::new(),
            late_ns: 0,
            before: 0,
            wrong_ns: 0,
            wrong_until: 0,
            numbers: None,
            counted: None,
        }
    }

    /// Hands over what has arrived by `now`.
    fn until(&mut self, now: Ns, receiver: &Receiver) {
        while self.next <= self.last {
            let sample = self.next * BLOCK as i64;
            let more = if self.late.contains(&self.next) {
                self.late_ns
            } else {
                MS
            };
            let taken = start() + i128::from((self.next + 1) * BLOCK_NS);
            let at = (taken + i128::from(more)).max(self.before);
            if at > now {
                return;
            }
            self.before = at;
            let wrong = if self.next < self.wrong_until {
                self.wrong_ns / 1_000 * i64::from(RATE) / 1_000_000
            } else {
                0
            };
            self.next += 1;
            let tones: Vec<f64> = match &self.numbers {
                Some(list) => list.iter().map(|c| TONES[usize::from(*c)]).collect(),
                None => self.hz.to_vec(),
            };
            let channels: Vec<Vec<f32>> = tones
                .iter()
                .map(|hz| (0..BLOCK as i64).map(|i| tone(*hz, sample + i)).collect())
                .collect();
            let first = START_S * i64::from(RATE) + sample - wrong;
            let account = match &mut self.counted {
                Some(counted) => counted.account(None, RATE, BLOCK, at),
                None => Account::taken(first, RATE, CLOCK).after(BLOCK_NS as u32),
            };
            let arrival = Arrival {
                source: self.name,
                account: &account,
                trip: None,
                channels: &channels,
                numbers: self.numbers.as_deref(),
                map: &self.map,
                mode: self.mode,
            };
            receiver.arrived_at(&arrival, at, CLOCK);
        }
    }
}

fn start() -> Ns {
    i128::from(START_S) * 1_000_000_000
}

/// A receiver on a card of two channels.
struct Rig {
    receiver: Receiver,
    out: ReceiverOut,
    /// The card's calls so far.
    calls: i64,
}

impl Rig {
    fn new(margin_ns: i64) -> Self {
        Self::with(ReceiveSettings {
            margin_ns,
            ..Default::default()
        })
    }

    fn with(settings: ReceiveSettings) -> Self {
        let (receiver, out) = ends(RATE, 2, settings);
        Self {
            receiver,
            out,
            calls: 0,
        }
    }

    /// The card's next block, side by side, after what has arrived by then.
    fn step(&mut self, feeds: &mut [&mut Feed]) -> Vec<f32> {
        self.step_by(feeds, |now| (now, CLOCK))
    }

    /// The same where the card reads the time `now` as `read(now)`.
    fn step_by(&mut self, feeds: &mut [&mut Feed], read: impl Fn(Ns) -> (Ns, Clock)) -> Vec<f32> {
        let now = start() + i128::from(self.calls * BLOCK_NS);
        for feed in feeds {
            feed.until(now, &self.receiver);
        }
        self.calls += 1;
        let mut mix = vec![0.0; 2 * BLOCK];
        let (read, clock) = read(now);
        self.out.add_at(&mut mix, 2, LATENCY_NS, read, clock);
        mix
    }

    /// The sample being taken as the first frame of the last block is heard.
    fn heard(&self) -> i64 {
        (self.calls - 1) * BLOCK as i64 + LATENCY_NS * i64::from(RATE) / 1_000_000_000
    }

    fn playout(&self, source: &str) -> RoutePlayout {
        self.receiver.playout(source).expect("it plays")
    }
}

/// The furthest one of the card's channels is from the tone `hz` of `delay_ms` ago.
fn off(rig: &Rig, mix: &[f32], channel: usize, hz: f64, delay_ms: i64) -> f32 {
    let from = rig.heard() - delay_ms * i64::from(RATE) / 1_000;
    mix.iter()
        .skip(channel)
        .step_by(2)
        .enumerate()
        .map(|(i, x)| (x - tone(hz, from + i as i64)).abs())
        .fold(0.0, f32::max)
}

/// The largest step from one sample to the next on the card's first channel.
fn largest_step(heard: &[f32]) -> f32 {
    let first: Vec<f32> = heard.iter().step_by(2).copied().collect();
    first
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

/// Calls of the card that only tell its time, and one more for a fade to be over.
const BEGUN: i64 = 12;

/// A delay set by hand is the delay played, from the first sample that is heard on.
#[test]
fn a_delay_set_by_hand_is_played_from_the_first_sample() {
    let mut rig = Rig::new(4 * MS);
    let mut feed = Feed::new("A", DelayMode::Set(40));
    let mut told = 0;
    for _ in 0..600 {
        let mix = rig.step(&mut [&mut feed]);
        if let Some(p) = rig.receiver.playout("A") {
            told += 1;
            assert!((p.delay_ms - 40.0).abs() < 0.03, "{} ms", p.delay_ms);
        }
        if rig.calls > BEGUN {
            let off = off(&rig, &mix, 0, 440.0, 40);
            assert!(off < 0.01, "call {}: off by {off}", rig.calls);
        }
    }
    assert!(told > 580, "{told} calls played");
    let p = rig.playout("A");
    assert_eq!(p.mode, DelayMode::Set(40));
    assert!(p.needs_ms > 10.0 && !p.too_short(), "{p:?}");
    assert_eq!((p.missing_samples, p.concealed, p.rises), (0, 0, 0));
    assert_eq!(rig.receiver.need_ms(), None, "it asks for nothing");
}

/// The card reads another clock, years off, at one call: it plays on to the sample.
#[test]
fn one_odd_moment_of_the_clock_is_not_heard() {
    let run = |odd: i64| {
        let mut rig = Rig::new(4 * MS);
        let mut feed = Feed::new("A", DelayMode::Set(40));
        let mut tape = Vec::new();
        for call in 0..800 {
            tape.extend(rig.step_by(&mut [&mut feed], |now| match call == odd {
                true => (now + 1_000_000 * start(), Clock::Site(3)),
                false => (now, CLOCK),
            }));
        }
        (tape, rig.playout("A").missing_samples)
    };
    let plain = run(-1);
    assert_eq!(plain.1, 0);
    for odd in [30, 500] {
        assert!(run(odd) == plain, "call {odd}");
    }
}

/// Sound that comes too late for a delay set by hand moves it by nothing: it is missing,
/// covered and counted, and the state says that the path needs more. The lowest delay
/// follows the same path up.
#[test]
fn a_delay_set_by_hand_stays_when_the_path_needs_more() {
    let run = |mode| {
        let mut rig = Rig::new(0);
        let mut feed = Feed::new("A", mode);
        (feed.late, feed.late_ns) = (vec![600, 1_000, 1_400], 60 * MS);
        for _ in 0..2_000 {
            rig.step(&mut [&mut feed]);
            if let (DelayMode::Set(ms), Some(p)) = (mode, rig.receiver.playout("A")) {
                assert!((p.delay_ms - f64::from(ms)).abs() < 0.03, "{p:?}");
            }
        }
        rig.out.card_fault(2);
        rig.playout("A")
    };
    let set = run(DelayMode::Set(40));
    assert!(set.too_short() && set.needs_ms > 60.0, "{set:?}");
    assert!(set.missing_samples > 0 && set.concealed >= 3, "{set:?}");
    assert!((60.0..200.0).contains(&set.concealed_ms), "{set:?}");
    assert_eq!((set.rises, set.card_errors), (0, 2));
    let lowest = run(DelayMode::Lowest);
    assert!(lowest.delay_ms > 60.0 && lowest.rises > 0, "{lowest:?}");
    assert!(!lowest.too_short());
}

/// On top of what a path needs comes a share of it where the delay follows that, and the fixed
/// room alone where the delay is set by hand.
#[test]
fn a_delay_set_by_hand_has_no_share_on_top() {
    for (mode, want) in [
        (DelayMode::Lowest, 1_500_000),
        (DelayMode::Set(60), 300_000),
    ] {
        let mut rig = Rig::new(0);
        let mut feed = Feed::new("A", mode);
        // (Learned the second time: 30 ms. The block of 5 ms is not counted.)
        (feed.late, feed.late_ns) = (vec![600, 1_000], 30 * MS);
        for _ in 0..1_400 {
            rig.step(&mut [&mut feed]);
        }
        let needs = rig.receiver.0.sources.lock_ok()[0].needs.now();
        assert_eq!(needs.part(Part::Network), 30 * MS, "{mode:?}");
        assert_eq!(needs.part(Part::Safety), want, "{mode:?}");
    }
}

/// How a source is played whose blocks come 60 ms late now and then, where the network is
/// waited for as `net_wait` says: the state at first and at last, and what is allowed for
/// the network and what it asks for, in ms.
fn waiting(net_wait: NetWait) -> (RoutePlayout, RoutePlayout, [i64; 2]) {
    let mut rig = Rig::with(ReceiveSettings {
        margin_ns: 0,
        net_wait,
        ..Default::default()
    });
    let mut feed = Feed::new("A", DelayMode::Lowest);
    (feed.late, feed.late_ns) = (vec![600, 1_000, 1_400], 60 * MS);
    let mut first = None;
    for _ in 0..2_000 {
        rig.step(&mut [&mut feed]);
        let now = rig.receiver.playout("A");
        if let (NetWait::Fixed(_), Some(first), Some(now)) = (net_wait, &first, &now) {
            let first: &RoutePlayout = first;
            assert!((now.needs_ms - first.needs_ms).abs() < 0.05, "{now:?}");
            assert!((now.delay_ms - first.delay_ms).abs() < 0.05, "{now:?}");
        }
        first = first.or(now);
    }
    let list = rig.receiver.0.sources.lock_ok();
    let ms = |ns: &AtomicI64| ns.load(Ordering::Relaxed) / MS;
    let net = [ms(&list[0].net_ns), ms(&list[0].net_learned_ns)];
    drop(list);
    (first.expect("it played"), rig.playout("A"), net)
}

/// A fixed wait for the network is that from the first sound on: nothing that comes late
/// moves the delay, it is missing and counted, and what the network asks for is told.
#[test]
fn a_fixed_wait_for_the_network_never_moves() {
    let (short, last, net) = waiting(NetWait::Fixed(6 * MS));
    assert_eq!(net[0], 6);
    assert!((58..=62).contains(&net[1]), "{net:?}");
    assert!(last.missing_samples > 0 && last.rises == 0, "{last:?}");
    // The rest of the delay is the same whatever the figure is.
    let (long, last, net) = waiting(NetWait::Fixed(80 * MS));
    assert!(
        (long.delay_ms - short.delay_ms - 74.0).abs() < 0.1,
        "{long:?}"
    );
    assert_eq!((last.missing_samples, last.rises, net[0]), (0, 0, 80));
}

/// Under a ceiling the delay grows as far as that, and what comes later is missing. With
/// nothing set it grows until nothing is.
#[test]
fn a_ceiling_holds_the_wait_for_the_network() {
    let (first, last, net) = waiting(NetWait::Ceiling(20 * MS));
    assert_eq!(net[0], 20);
    assert!((58..=62).contains(&net[1]), "{net:?}");
    assert!(
        last.rises > 0 && last.needs_ms < first.needs_ms + 20.0,
        "{last:?}"
    );
    let (_, auto, net) = waiting(NetWait::Auto);
    assert_eq!(net[0], net[1]);
    assert!(auto.needs_ms > last.needs_ms + 35.0, "{auto:?}");
    assert!(auto.missing_samples < last.missing_samples, "{auto:?}");
}

/// A clock that is too old for 5 s and then right: 3 s later the source is heard, at the
/// delay it has with a clock that was right all along, and says that it needs no more.
#[test]
fn after_a_wrong_clock_is_set_the_delay_is_the_usual_one() {
    let run = |wrong_ms: i64| {
        let mut rig = Rig::new(0);
        let mut feed = Feed::new("A", DelayMode::Lowest);
        (feed.wrong_ns, feed.wrong_until) = (wrong_ms * MS, 1_000);
        let mut last = Vec::new();
        for k in 0..1_600 {
            let mix = rig.step(&mut [&mut feed]);
            if k >= 1_500 {
                last.extend(mix.iter().step_by(2).copied());
            }
        }
        (rig.playout("A"), last)
    };
    let (usual, _) = run(0);
    assert!((5.0..40.0).contains(&usual.delay_ms), "{usual:?}");
    for wrong_ms in [300, 600, 1_000, -1_000] {
        let (p, last) = run(wrong_ms);
        assert!(
            (p.delay_ms - usual.delay_ms).abs() < 5.0 && (p.needs_ms - usual.needs_ms).abs() < 5.0,
            "{wrong_ms} ms: {p:?}, usually {usual:?}"
        );
        // Each tenth of a second of the last half has the tone in it.
        for tenth in last.chunks(RATE as usize / 10) {
            let most = tenth.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            assert!(most > 0.2, "{wrong_ms} ms: {most}");
        }
    }
}

/// A delay set by hand so short that nothing ever comes in time: nothing is heard, and it
/// is counted from the source's first sample on.
#[test]
fn a_delay_that_is_far_too_short_is_counted_from_the_start() {
    let mut rig = Rig::new(0);
    let mut feed = Feed::new("A", DelayMode::Set(1));
    for _ in 0..400 {
        rig.step(&mut [&mut feed]);
    }
    let p = rig.playout("A");
    assert!(p.too_short(), "{p:?}");
    // (All but the first moments, in which the card only tells its time.)
    let all = 400 * BLOCK as u64;
    assert!((all * 9 / 10..=all).contains(&p.missing_samples), "{p:?}");
}

/// The automatic delay is the lowest one and the margin; both wait for the site's floor,
/// which does not count as a need; a delay set by hand does not wait for it.
#[test]
fn the_automatic_delay_is_the_lowest_and_the_margin() {
    let mut rigs = [Rig::new(4 * MS), Rig::new(4 * MS), Rig::new(4 * MS)];
    let mut feeds =
        [DelayMode::Lowest, DelayMode::Auto, DelayMode::Set(30)].map(|mode| Feed::new("A", mode));
    let mut run = |rigs: &mut [Rig; 3], calls: usize| {
        for _ in 0..calls {
            for (rig, feed) in rigs.iter_mut().zip(&mut feeds) {
                rig.step(&mut [feed]);
            }
        }
        [0, 1, 2].map(|i| rigs[i].playout("A").delay_ms)
    };
    let [lowest, auto, set] = run(&mut rigs, 300);
    assert!((auto - lowest - 4.0).abs() < 0.05, "{lowest} and {auto}");
    assert!((set - 30.0).abs() < 0.03, "{set}");
    let need = rigs[1].receiver.need_ms().expect("a need");
    assert!((need - auto).abs() < 0.3, "{need} for {auto}");
    for rig in &rigs {
        rig.receiver.follow_floor(Some(50));
    }
    let [lowest, auto, set] = run(&mut rigs, 100);
    assert!((lowest - 50.0).abs() < 0.1 && (auto - 50.0).abs() < 0.1);
    assert!((set - 30.0).abs() < 0.03, "{set}");
    let after = rigs[1].receiver.need_ms().expect("a need");
    assert!((after - need).abs() < 0.3, "the floor is no need: {after}");
}

/// One source goes and another comes on the same channel: the one fades out, the other in,
/// with no step, and from then on only the new one is heard, at its own delay.
#[test]
fn a_change_of_source_makes_no_step() {
    let mut rig = Rig::new(0);
    let mut a = Feed::new("A", DelayMode::Set(30));
    let mut b = Feed::new("B", DelayMode::Set(45));
    b.hz[0] = 330.0;
    b.next = 300;
    let mut heard = Vec::new();
    for _ in 0..300 {
        heard.extend(rig.step(&mut [&mut a]));
    }
    rig.receiver.gone("A");
    for k in 0..300 {
        let mix = rig.step(&mut [&mut b]);
        if k > 20 {
            let off = off(&rig, &mix, 0, 330.0, 45);
            assert!(off < 0.01, "call {k}: off by {off}");
        }
        heard.extend(mix);
    }
    let step = largest_step(&heard);
    assert!(step < 0.04, "a step of {step}");
    assert!(rig.receiver.playout("A").is_none());
    assert_eq!(rig.playout("B").missing_samples, 0);
    assert!(rig.out.voices.len() == 1 && rig.out.done.is_empty());
}

/// Another map for a source that plays: what stays on its channel goes on as if nothing had
/// happened, and what is new is there. Another delay set by hand is in force at once.
#[test]
fn another_map_or_delay_is_taken_without_a_step() {
    let mut rig = Rig::new(0);
    let mut feed = Feed::new("A", DelayMode::Set(30));
    let mut heard = Vec::new();
    for k in 0..600 {
        if k == 300 {
            feed.map = vec![(0, 0), (1, 1)];
        }
        let mix = rig.step(&mut [&mut feed]);
        if rig.calls > BEGUN {
            let off = off(&rig, &mix, 0, 440.0, 30);
            assert!(off < 0.01, "call {k}: off by {off}");
        }
        let other = off(&rig, &mix, 1, 700.0, 30);
        match k {
            0..300 => assert!(mix.iter().skip(1).step_by(2).all(|x| *x == 0.0)),
            305.. => assert!(other < 0.01, "call {k}: off by {other}"),
            _ => {}
        }
        heard.extend(mix);
    }
    feed.mode = DelayMode::Set(60);
    // (One call until a block brings it.)
    for _ in 0..2 {
        heard.extend(rig.step(&mut [&mut feed]));
    }
    let p = rig.playout("A");
    assert!((p.delay_ms - 60.0).abs() < 0.03, "{p:?}");
    for _ in 0..20 {
        heard.extend(rig.step(&mut [&mut feed]));
    }
    let step = largest_step(&heard);
    assert!(step < 0.04, "a step of {step}");
    assert_eq!(rig.playout("A").missing_samples, 0);
}

/// A source that stops is one gap; what is missing after its first moments is not counted
/// as sound lost, and it no longer asks for a delay.
#[test]
fn a_source_that_stops_is_one_gap() {
    let mut rig = Rig::new(0);
    let mut feed = Feed::new("A", DelayMode::Lowest);
    feed.last = 299;
    for _ in 0..400 {
        rig.step(&mut [&mut feed]);
    }
    let p = rig.playout("A");
    assert_eq!((p.concealed, p.faded_out), (1, 1), "{p:?}");
    assert_eq!(p.missing_samples, 0, "it sent nothing: {p:?}");
    assert_eq!(rig.receiver.need_ms(), None);
    for _ in 0..100 {
        rig.step(&mut [&mut feed]);
    }
    assert_eq!(rig.playout("A").missing_samples, p.missing_samples);
}

/// How late a card's calls come is what two moments apart reached: one late call alone says
/// nothing, and neither do a card's first seconds.
#[test]
fn a_cards_calls_are_as_late_as_two_moments_apart() {
    let run = |late: &[i64]| {
        let mut calls = Calls::new(RATE);
        let mut found = None;
        for k in 0..4_000i64 {
            let late_ns = if late.contains(&k) { 3 * MS } else { 0 };
            let now = start() + i128::from(k * BLOCK_NS + late_ns);
            found = calls.note(k * BLOCK as i64, LATENCY_NS - late_ns, now);
            assert!(found.is_none() || k >= 2_400, "too soon, at call {k}");
        }
        found.expect("seen for long enough")
    };
    assert_eq!(run(&[]), 0);
    assert_eq!(run(&[1_500]), 0);
    assert_eq!(run(&[100, 300, 1_500]), 0, "the first seconds do not count");
    assert_eq!(run(&[1_500, 2_500]), 3 * MS);
}

/// One late moment in a source's first second is waited for while nothing else is known of its
/// path, and not held once more is: in the third second the source is played at once at the
/// delay of one that was never late, and nothing of it is missing.
#[test]
fn one_late_moment_at_the_start_is_not_held() {
    let run = |late: &[i64]| {
        let mut rig = Rig::new(0);
        let mut feed = Feed::new("A", DelayMode::Lowest);
        (feed.late, feed.late_ns) = (late.to_vec(), 30 * MS);
        let mut told = Vec::new();
        for k in 1..=1_200 {
            rig.step(&mut [&mut feed]);
            if [180, 600, 1_200].contains(&k) {
                let p = rig.playout("A");
                told.push((p.needs_ms, p.delay_ms, p.missing_samples));
            }
        }
        told
    };
    let (usual, late) = (run(&[]), run(&[100]));
    assert!(late[0].0 - usual[0].0 > 20.0, "{late:?}, usually {usual:?}");
    assert!(late[0].1 - usual[0].1 > 20.0, "{late:?}, usually {usual:?}");
    for k in [1, 2] {
        assert!((late[k].0 - usual[k].0).abs() < 0.5, "{late:?}, {usual:?}");
        assert!((late[k].1 - usual[k].1).abs() < 0.5, "{late:?}, {usual:?}");
        assert_eq!(late[k].2, late[0].2, "{late:?}");
    }
}

/// The card's calls are read by a clock that is set back by 12 ms: a few seconds later its
/// sources need what they did, and its calls are not taken to come late.
#[test]
fn a_clock_that_is_set_back_leaves_no_delay_behind() {
    let mut rig = Rig::new(0);
    let mut feed = Feed::new("A", DelayMode::Lowest);
    let mut before = None;
    for k in 0..5_000 {
        let back = Ns::from(if k < 1_000 { 0 } else { 12 * MS });
        rig.step_by(&mut [&mut feed], |now| (now - back, CLOCK));
        if k == 999 {
            before = Some(rig.playout("A").needs_ms);
        }
        if k == 1_600 {
            let needs = rig.playout("A").needs_ms;
            let before = before.expect("it played");
            assert!(needs < before + 0.5, "{needs} ms, {before} before");
        }
    }
    let late = rig.receiver.calls_late_ns();
    assert!(late.is_some_and(|ns| ns < 100_000), "{late:?}");
}

/// A source heard in another run begins at the delay its path was found to need then, not
/// at what a path nothing is known of is allowed.
#[test]
fn a_source_heard_before_begins_at_the_delay_it_needed() {
    // Blocks 20 ms late in two seconds.
    let feed = |late: &[i64]| {
        let mut feed = Feed::new("A", DelayMode::Lowest);
        feed.late = late.to_vec();
        feed.late_ns = 20 * MS;
        feed
    };
    let mut rig = Rig::new(0);
    let mut first = feed(&[1_300, 1_900]);
    for _ in 0..2_600 {
        rig.step(&mut [&mut first]);
    }
    let now = start() + i128::from(rig.calls * BLOCK_NS);
    let kept = rig.receiver.learned_at(1_000_000, now);
    assert_eq!(kept.len(), 1);
    assert_eq!((kept[0].source.as_str(), kept[0].late_ns), ("A", 20 * MS));

    let mut needs = Vec::new();
    for kept in [kept, Vec::new()] {
        let mut rig = Rig::new(0);
        rig.receiver.set_kept(kept);
        let mut again = feed(&[]);
        for _ in 0..100 {
            rig.step(&mut [&mut again]);
        }
        needs.push(rig.playout("A").needs_ms);
    }
    // (2 ms are allowed a path nothing is known of. On top of the 20 ms comes a
    // twentieth, on top of the 2 ms the least, 0.3 ms.)
    assert!((needs[0] - needs[1] - 18.7).abs() < 0.3, "{needs:?}");
}

/// The transmitter's channels in the blocks and those of them that are routed, from the
/// card's call on that is named first. (A route is taken away here before the transmitter
/// leaves the channel out.)
const CHANGES: [(i64, &[u16], &[u16]); 5] = [
    (0, &[0, 1], &[0, 1]),
    (1_000, &[0, 1, 2], &[0, 1, 2]),
    (1_100, &[0, 1, 2], &[1, 2]),
    (1_200, &[2, 1], &[1, 2]),
    (1_300, &[1], &[1]),
];

/// Routes from a source are added and removed while one of its channels plays on: that one
/// is heard sample for sample as without the changes, at the same delay and with the same
/// counts, also where the path has taught a long delay and where the source has no numbers.
/// The others fade in and out.
#[test]
fn routes_added_and_removed_are_not_heard_in_the_channel_that_stays() {
    let run = |changes: &[(i64, &[u16], &[u16])], late: &[i64], numbered: bool| {
        let mut rig = Rig::new(0);
        let mut feed = Feed::new("A", DelayMode::Lowest);
        (feed.late, feed.late_ns) = (late.to_vec(), 30 * MS);
        feed.counted = (!numbered).then(Counted::default);
        let (mut heard, mut told) = (Vec::new(), Vec::new());
        for k in 0..1_400 {
            if let Some((_, held, routed)) = changes.iter().find(|c| c.0 == k) {
                feed.numbers = Some(held.to_vec());
                // (The second channel on the card's first, the others on its second.)
                feed.map = (held.iter().enumerate())
                    .filter(|(_, c)| routed.contains(*c))
                    .map(|(i, c)| (i, u16::from(*c != 1)))
                    .collect();
            }
            heard.extend(rig.step(&mut [&mut feed]));
            told.push(rig.receiver.playout("A").map(|p| {
                let gaps = (p.concealed, p.faded_out, p.rises);
                (p.delay_ms, p.needs_ms, p.missing_samples, gaps)
            }));
        }
        assert_eq!(rig.out.voices.len(), 1, "what went has faded out");
        (heard, told)
    };
    for (late, numbered) in [
        (&[][..], true),
        (&[300, 700][..], true),
        (&[][..], false),
        (&[300, 700][..], false),
    ] {
        let what = format!("late {late:?}, numbered {numbered}");
        let (heard, told) = run(&CHANGES, late, numbered);
        let (even, usual) = run(&CHANGES[..1], late, numbered);
        let first = |heard: &[f32]| heard.iter().step_by(2).copied().collect::<Vec<_>>();
        let (stays, always) = (first(&heard), first(&even));
        let other = stays.iter().zip(&always).position(|(a, b)| a != b);
        assert_eq!(other, None, "{what}: the first sample that is another");
        assert_eq!(told, usual, "{what}");
        let (before, after) = (told[999].expect("it plays"), told[1_399].expect("it plays"));
        assert_eq!(before.2, after.2, "{what}: nothing is missing");
        if late.is_empty() {
            assert!(!numbered || after.2 == 0, "{what}: {}", after.2);
        } else {
            assert!(before.0 > 30.0, "{what}: {} ms", before.0);
        }
        // The card's other channel: no step at any change, and silent at the end.
        let others: Vec<f32> = heard.iter().skip(1).step_by(2).copied().collect();
        let from = 990 * BLOCK;
        let step = (others[from..].windows(2))
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(step < 0.06, "{what}: a step of {step}");
        assert!(
            others[1_190 * BLOCK..1_200 * BLOCK]
                .iter()
                .any(|x| x.abs() > 0.2)
        );
        assert!(others[1_302 * BLOCK..].iter().all(|x| *x == 0.0), "{what}");
    }
}

/// A receiver that stood still for 60 ms, three times, and whose card's buffer ran empty: each
/// time its source is heard at its delay again from the first blocks on, not later by what was
/// lost. What lay here meanwhile was not late on its way: the path needs no more than before.
#[test]
fn a_card_that_ran_empty_plays_its_sources_at_their_delay() {
    for mode in [DelayMode::Set(40), DelayMode::Auto] {
        let mut rig = Rig::new(4 * MS);
        let mut feed = Feed::new("A", mode);
        for _ in 0..600 {
            rig.step(&mut [&mut feed]);
        }
        let before = rig.playout("A");
        for _ in 0..3 {
            // (Twelve blocks were never asked for.)
            rig.calls += 12;
            rig.out.card_fault(1);
            // (And what came in that time is looked at after it.)
            feed.before = start() + i128::from(rig.calls * BLOCK_NS);
            for call in 0..400 {
                let mix = rig.step(&mut [&mut feed]);
                let (now, was) = (rig.playout("A").delay_ms, before.delay_ms);
                assert!((now - was).abs() < 0.5, "{mode:?}: {now}, not {was}");
                if mode == DelayMode::Set(40) && call > 4 {
                    let off = off(&rig, &mix, 0, 440.0, 40);
                    assert!(off < 0.02, "call {call}: off by {off}");
                }
            }
        }
        let after = rig.playout("A");
        assert_eq!(after.missing_samples, before.missing_samples);
        assert_eq!((after.rises, after.card_errors), (before.rises, 3));
        assert!(after.needs_ms < before.needs_ms + 0.5, "{after:?}");
    }
}
