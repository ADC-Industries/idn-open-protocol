//! The timed path in pretend time: a desk that sends frames, a network that is late or
//! loses them, and a card that asks for blocks. Nothing here sleeps, and each sample that
//! comes out can say which sample of the source it is.

use super::*;
use crate::wire::Entry;

const MS: i64 = 1_000_000;
const RATE: f64 = crate::RATE as f64;
/// When the pretend desk and card start.
const START: Ns = 5_000_000_000;
/// The shortest time a packet takes on the network: 3 ms, 144 samples.
const TRANSIT: i64 = 3 * MS;
const TRANSIT_SAMPLES: f64 = 144.0;
/// How long after the card's call a block's first frame is heard.
const LATENCY: i64 = 4 * MS;
const BLOCK: usize = 128;

/// Sound as it is, in place of a codec: what is made up holds the last sample.
struct Plain {
    pcm: Vec<f32>,
}

impl Decode for Plain {
    const LOOK_AHEAD: usize = 0;
    const OVERLAP: usize = 0;

    fn make() -> Option<Self> {
        Some(Plain { pcm: Vec::new() })
    }

    fn frame(&mut self, data: Option<&[u8]>, samples: usize) -> Option<&[f32]> {
        match data {
            Some(b) => {
                self.pcm.clear();
                let words = b.as_chunks::<4>().0;
                self.pcm
                    .extend(words.iter().map(|w| f32::from_le_bytes(*w)));
            }
            None => {
                let last = self.pcm.last().copied().unwrap_or(0.0);
                self.pcm.clear();
                self.pcm.resize(samples, last);
            }
        }
        Some(&self.pcm)
    }
}

/// What becomes of a frame.
enum Fate {
    /// It comes, this much later than the quickest, ns.
    Comes(i64),
    Lost,
    /// The desk did not send in its time: its number goes to the next one sent.
    Unsent,
}

fn on_time(_: f64) -> Fate {
    Fate::Comes(0)
}

/// A sound whose every sample within a second is another: it says its own place.
fn stair(n: i64) -> f32 {
    n.rem_euclid(48_000) as f32 / 48_000.0 * 0.8 - 0.4
}

/// A sound that is the same all the time: what is less of it was not heard.
fn flat(_: i64) -> f32 {
    0.3
}

/// The longest that going over from one place in the sound to another may take: 5 ms.
const FADE: usize = 240;

/// One channel's coder: the samples of a frame to its data.
type Coder = Box<dyn FnMut(&[f32]) -> Vec<u8>>;

struct Bench<D> {
    input: In<D>,
    out: Out,
    shared: Arc<Shared>,
    wave: fn(i64) -> f32,
    coders: Vec<Coder>,
    /// Samples a frame.
    frame: usize,
    /// How much slower than 48 kHz the card runs, in parts in a million.
    card_ppm: f64,
    /// How long the card had nothing to play in all, ns: its count stands behind by that.
    card_lost: i64,
    /// The same of the desk.
    desk_ppm: f64,
    /// What the desk's clock was set by, ns: its packets' times and nothing else.
    set_by: i64,
    /// The desk says which frames it sent late itself, as the real one does.
    tells: bool,
    told: bool,
    /// The thread that covers late frames wakes this much too late, ns, and looks next at
    /// `look_at`. `None`: it looks whenever the card asks.
    wakes_late: Option<i64>,
    look_at: Ns,
    /// The most frames counted as covered at any look.
    most_covered: u64,
    /// Frames of the source so far, and the next number to send.
    taken: i64,
    seq: u32,
    /// How much later than its time the card's call of this number comes, ns.
    card_late: fn(i64) -> i64,
    /// The desk and this machine are on the site clock, the desk's this much ahead, ns.
    site: Option<i64>,
    /// The desk stamps its frames this much off, ns: its own clock is wrong.
    desk_off: i64,
    /// The session's round trip, told once a second, ns, and when it is told next.
    trip: Option<i64>,
    trip_at: Ns,
    on_the_way: Vec<(Ns, Audio)>,
    /// The card's frames so far.
    asked: i64,
    /// What was heard, and when (in the source's samples).
    heard: Vec<([f32; 2], f64)>,
}

impl<D: Decode> Bench<D> {
    /// Channel 1 on the left; channel 2, the same sound upside down, on the right.
    fn new(wave: fn(i64) -> f32, frame: usize, coders: Vec<Coder>) -> Self {
        Self::waiting(NetWait::Auto, wave, frame, coders)
    }

    /// The same, the network waited for as `wait` says.
    fn waiting(wait: NetWait, wave: fn(i64) -> f32, frame: usize, coders: Vec<Coder>) -> Self {
        // (No share of the delay on top but where a test asks for one: so the room is the
        // same whatever was learned.)
        Self::sharing(0, wait, wave, frame, coders)
    }

    /// The same, `share` hundredths of the delay waited on top.
    fn sharing(
        share: u32,
        wait: NetWait,
        wave: fn(i64) -> f32,
        frame: usize,
        coders: Vec<Coder>,
    ) -> Self {
        let mut settings = TimedSettings::default();
        settings.learn.wait = wait;
        settings.safety = Safety::of_pct(share);
        // (Nothing allowed for the network but what is learned, so each figure is exact.)
        settings.learn.first_ns = 0;
        let shared = Arc::new(Shared::default());
        let mut input = In::new(settings, shared.clone());
        input.offer(&Compiled {
            chans: vec![(1, 1.0, 0.0), (2, 0.0, 1.0)],
        });
        Bench {
            input,
            out: Out::new(settings, shared.clone()).unwrap(),
            shared,
            wave,
            coders,
            frame,
            card_ppm: 0.0,
            card_lost: 0,
            desk_ppm: 0.0,
            set_by: 0,
            tells: false,
            told: false,
            wakes_late: None,
            look_at: START,
            most_covered: 0,
            taken: 0,
            seq: u32::MAX - 100,
            card_late: |_| 0,
            site: None,
            desk_off: 0,
            trip: None,
            trip_at: START,
            on_the_way: Vec::new(),
            asked: 0,
            heard: Vec::new(),
        }
    }

    /// When the card's frame `n` is asked for.
    fn card_time(&self, n: i64) -> Ns {
        let played = n as f64 * 1e9 / RATE * (1.0 + self.card_ppm * 1e-6);
        START + i128::from(self.card_lost) + played.round() as i128
    }

    /// Runs until `seconds` after the start; `fate` is asked for each frame by the second
    /// it was taken at.
    fn run(&mut self, seconds: f64, fate: impl Fn(f64) -> Fate) {
        let end = START + (seconds * 1e9) as i128;
        loop {
            let now = self.card_time(self.asked);
            if now >= end {
                return;
            }
            if self.trip.is_some() && now >= self.trip_at {
                self.input.round_trip(self.trip, now);
                self.trip_at = now + 1_000_000_000;
            }
            self.send(now, &fate);
            self.on_the_way.sort_by_key(|p| p.0);
            loop {
                let comes = self.on_the_way.first().map(|p| p.0);
                let look = self.wakes_late.map(|_| self.look_at);
                let Some(at) = comes.into_iter().chain(look).min().filter(|t| *t <= now) else {
                    break;
                };
                if comes != Some(at) {
                    self.look(at);
                    continue;
                }
                let (at, packet) = self.on_the_way.remove(0);
                let taken = self
                    .site
                    .map(|ahead| Ns::from(packet.time) + Ns::from(ahead));
                self.input.arrived(&packet, at, taken);
            }
            if self.wakes_late.is_none() {
                self.input.overdue(now);
            }
            let mut block = [9.0f32; 2 * BLOCK];
            let late = (self.card_late)(self.asked / BLOCK as i64);
            self.out.block(&mut block, now + Ns::from(late), LATENCY);
            for (i, pair) in block.as_chunks::<2>().0.iter().enumerate() {
                let at = self.card_time(self.asked + i as i64) + i128::from(LATENCY) - START;
                self.heard.push((*pair, at as f64 * RATE / 1e9));
            }
            self.asked += BLOCK as i64;
        }
    }

    /// The thread for late frames looks, and sleeps as the real one does.
    fn look(&mut self, at: Ns) {
        let wait = self.input.overdue(at).max(200_000);
        self.look_at = at + Ns::from(wait + self.wakes_late.unwrap_or(0));
        self.most_covered = self.most_covered.max(self.counters().concealed);
    }

    /// The frames whose last sample was taken by `now` go on their way.
    fn send(&mut self, now: Ns, fate: &impl Fn(f64) -> Fate) {
        let slow = 1.0 + self.desk_ppm * 1e-6;
        let at = |n: i64| START + (length_ns(n, crate::RATE) as f64 * slow).round() as i128;
        while at(self.taken + self.frame as i64) <= now {
            let first = self.taken;
            self.taken += self.frame as i64;
            let fate = fate(first as f64 / RATE);
            if matches!(fate, Fate::Unsent) {
                continue;
            }
            let mut pcm: Vec<f32> = (first..self.taken).map(self.wave).collect();
            let mut entries = Vec::new();
            for (id, code) in (1u16..).zip(&mut self.coders) {
                entries.push(Entry {
                    id,
                    data: code(&pcm),
                });
                for x in &mut pcm {
                    *x = -*x;
                }
            }
            let seq = self.seq;
            self.seq = seq.wrapping_add(1);
            let Fate::Comes(late) = fate else {
                continue;
            };
            self.told = self.tells && late > if self.told { 2 * MS } else { 10 * MS };
            let packet = Audio {
                flow: 1,
                layout: 1,
                seq,
                time: (at(first) + i128::from(self.desk_off) + i128::from(self.set_by)) as u64,
                frame_samples: self.frame as u16,
                part: 0,
                parts: 1,
                flags: if self.told { SENT_LATE } else { 0 },
                entries,
            };
            let came = at(self.taken) + i128::from(TRANSIT + late);
            self.on_the_way.push((came, packet));
        }
    }

    /// One part of the delay as stated, ns.
    fn part(&self, part: Part) -> i64 {
        self.shared.parts[part as usize].load(Ordering::Relaxed)
    }

    /// The whole delay as stated, and as the playing end says it played, in samples.
    fn stated(&self) -> (f64, f64) {
        let sum: i64 = PARTS.iter().map(|p| self.part(*p)).sum();
        let played = self.shared.played_ns.load(Ordering::Relaxed);
        (sum as f64 * RATE / 1e9, played as f64 * RATE / 1e9)
    }

    /// What was heard in the last `seconds`.
    fn last(&self, seconds: f64) -> &[([f32; 2], f64)] {
        &self.heard[self.heard.len() - (seconds * RATE) as usize..]
    }

    /// For [`stair`]: the least and the most time from a sample's taking to its being
    /// heard in the last `seconds`, in samples; less the network's shortest where nothing
    /// can tell it.
    fn real(&self, seconds: f64) -> (f64, f64) {
        let mut real = (f64::INFINITY, f64::NEG_INFINITY);
        let whole = self.shared.network_whole.load(Ordering::Relaxed);
        let unseen = if whole { 0.0 } else { TRANSIT_SAMPLES };
        for w in self.last(seconds).windows(3) {
            let ([l, _], at) = &w[1];
            // (Away from the stair's edge, which the converter rounds.)
            let climbs = w[2].0[0] - w[0].0[0];
            if l.abs() > 0.3 || !(0.0..1e-4).contains(&climbs) {
                continue;
            }
            let source = (f64::from(*l) + 0.4) / 0.8 * 48_000.0;
            let delay = (at - source).rem_euclid(48_000.0) - unseen;
            real = (real.0.min(delay), real.1.max(delay));
        }
        assert!(real.0.is_finite(), "nothing heard");
        real
    }

    fn holes(&self) -> u64 {
        self.shared.holes.load(Ordering::Relaxed)
    }

    fn jumps(&self) -> u64 {
        self.shared.jumps.load(Ordering::Relaxed)
    }

    fn counters(&self) -> Counters {
        self.input.figures().1
    }

    /// Frames that were not heard themselves, and the times sound was missing after that.
    fn missed(&self) -> u64 {
        let c = self.counters();
        c.concealed + c.late + self.holes()
    }

    /// For [`flat`]: how many samples of the last `seconds` were not heard, or hardly.
    fn silent(&self, seconds: f64) -> usize {
        let hardly = |h: &&([f32; 2], f64)| h.0[0] < 0.15;
        self.last(seconds).iter().filter(hardly).count()
    }

    /// The largest step from one sample to the next in the last `seconds`.
    fn roughest(&self, seconds: f64) -> f32 {
        self.last(seconds)
            .windows(2)
            .map(|w| (w[1].0[0] - w[0].0[0]).abs())
            .fold(0.0, f32::max)
    }
}

fn plain(wave: fn(i64) -> f32, frame: usize) -> Bench<Plain> {
    plain_waiting(NetWait::Auto, wave, frame)
}

fn plain_waiting(wait: NetWait, wave: fn(i64) -> f32, frame: usize) -> Bench<Plain> {
    plain_sharing(0, wait, wave, frame)
}

fn plain_sharing(share: u32, wait: NetWait, wave: fn(i64) -> f32, frame: usize) -> Bench<Plain> {
    let coder =
        || -> Coder { Box::new(|pcm: &[f32]| pcm.iter().flat_map(|x| x.to_le_bytes()).collect()) };
    Bench::sharing(share, wait, wave, frame, vec![coder(), coder()])
}

fn near(a: f64, b: f64, by: f64, what: &str) {
    assert!((a - b).abs() <= by, "{what}: {a}, not {b}");
}

/// Every sample of the last `seconds` was heard as long after it was taken as is stated.
fn heard_as_stated<D: Decode>(b: &Bench<D>, seconds: f64, by: f64) {
    let (stated, played) = b.stated();
    let (least, most) = b.real(seconds);
    near(least, stated, by, "the least real delay");
    near(most, stated, by, "the most real delay");
    near(played, stated, by, "the delay said to be played");
}

/// Packets that come evenly: the delay stated is the delay heard, to the sample, and it is
/// the sum of what is known: nothing is allowed for a network that is never late.
#[test]
fn steady_packets_are_heard_as_stated() {
    let mut b = plain(stair, 240);
    b.run(4.0, on_time);
    heard_as_stated(&b, 1.5, 1.0);
    // The frame, the safety, the mix's room, the converter, the card's block and its delay,
    // the last stage.
    let known = 240.0 + 14.4 + 16.0 + 64.0 + 128.0 + 192.0 + 48.0;
    near(b.stated().0, known, 1.0, "the sum of what is known");
    assert_eq!((b.holes(), b.counters().lost, b.counters().late), (0, 0, 0));
}

/// Shorter frames need nothing here but the desk to send them: the delay falls by what the
/// frame is shorter.
#[test]
fn frames_of_half_the_length_are_heard_sooner() {
    let mut b = plain(stair, 120);
    b.run(4.0, on_time);
    heard_as_stated(&b, 1.5, 1.0);
    near(b.part(Part::Source) as f64, 2.5e6, 1.0, "the frame's part");
    assert_eq!(b.holes(), 0);
}

/// One late second raises nothing; a second one apart from it raises the delay by just the
/// lateness, and from then on late packets are heard.
#[test]
fn two_late_seconds_raise_the_delay_and_one_does_not() {
    let late_in = |from: f64| {
        move |t: f64| {
            // Every third packet of that second, 4 ms late.
            let frame = (t * RATE / 240.0).round() as i64;
            let late = (from..from + 1.0).contains(&t) && frame % 3 == 1;
            Fate::Comes(if late { 4 * MS } else { 0 })
        }
    };
    let mut b = plain(stair, 240);
    b.run(7.0, on_time);
    let before = b.stated().0;
    b.run(11.0, late_in(7.0));
    near(b.part(Part::Network) as f64, 0.0, 1e4, "after one, ns");
    near(b.stated().0, before, 1.0, "after one");
    heard_as_stated(&b, 1.5, 1.0);
    assert!(b.counters().concealed > 0, "too late to be heard");

    b.run(15.0, late_in(12.0));
    near(b.part(Part::Network) as f64, 4e6, 1e4, "after two, ns");
    near(b.stated().0, before + 192.0, 1.0, "after two");
    heard_as_stated(&b, 1.5, 1.0);

    let (covered, holes) = (b.counters().concealed, b.holes());
    b.run(18.0, late_in(16.0));
    assert_eq!((b.counters().concealed, b.holes()), (covered, holes));
    assert_eq!(b.counters().lost, 0, "late, never lost");
    heard_as_stated(&b, 1.5, 1.0);
}

/// Nothing comes for 0.7 s, twice, and then all of it at once: that is counted, and the delay
/// is what it was.
#[test]
fn a_dead_network_is_not_waited_for() {
    let mut b = plain(stair, 240);
    b.run(7.0, on_time);
    let before = b.stated().0;
    let dead = |t: f64| {
        let mut until = [8.7, 12.7].into_iter();
        let until = until.find(|until| (until - 0.7..*until).contains(&t));
        Fate::Comes(until.map_or(0, |until| ((until - t) * 1e9) as i64))
    };
    b.run(16.0, dead);
    near(b.part(Part::Network) as f64, 0.0, 1e4, "the network, ns");
    near(b.stated().0, before, 1.0, "the delay");
    heard_as_stated(&b, 1.5, 1.0);
    let figures = b.shared.figures();
    assert_eq!(figures.dead_moments, 2);
    near(figures.longest_dead_ms, 705.0, 6.0, "the longest, ms");
}

/// A desk short of processor from the tenth second on, for twelve: every 400 ms it stands still
/// for 20 to 150 ms, and sends all of that time at once.
fn short_of_processor(t: f64) -> Fate {
    const STOPS: [i64; 7] = [40, 70, 120, 150, 20, 90, 60];
    let ms = (t * 200.0).round() as i64 * 5 - 10_000;
    if !(0..12_000).contains(&ms) {
        return Fate::Comes(0);
    }
    let stop = STOPS[(ms / 400) as usize % STOPS.len()];
    Fate::Comes((stop - ms % 400).max(0) * MS)
}

/// Its sound is heard but for what is missing until the longest stop so far was met once,
/// whether it says that it is late or not; and the state says which it is.
#[test]
fn a_desk_short_of_processor_is_heard() {
    for tells in [true, false] {
        let mut b = plain(flat, 240);
        b.tells = tells;
        b.run(9.9, on_time);
        assert_eq!(b.missed(), 0);
        b.run(11.5, short_of_processor);
        // (The stops: 40, and 30, 45 and 25 ms more than was waited for by then.)
        let silent = b.silent(1.6) as f64 / 48.0;
        assert!(silent < 150.0, "{silent} ms, {tells}");
        b.run(22.5, short_of_processor);
        let silent = b.silent(11.0) as f64 / 48.0;
        assert!(silent < 1.0, "{silent} ms after that, {tells}");
        assert_eq!(b.counters().lost, 0, "late, never lost");
        assert_eq!(b.counters().desk_late > 0, tells);
    }
}

/// Once a desk that says so is in time again its sound is back at the delay it had, within a few
/// seconds. Of one that does not say it the lateness is the network's: two late seconds keep the
/// delay.
#[test]
fn a_desk_in_time_again_leaves_no_delay_behind() {
    for tells in [true, false] {
        let mut b = plain(stair, 240);
        b.tells = tells;
        b.run(9.9, on_time);
        let before = b.stated().0;
        b.run(22.0, short_of_processor);
        assert!(b.part(Part::Network) >= 149 * MS, "{tells}");
        assert!(b.shared.figures().brief_ms >= 90.0 || !tells);
        b.run(27.0, short_of_processor);
        assert_eq!(b.shared.figures().brief_ms, 0.0, "{tells}");
        let network = if tells { 0.0 } else { 150e6 };
        near(b.part(Part::Network) as f64, network, 1e4, "after it, ns");
        if tells {
            near(b.stated().0, before, 1.0, "the delay");
        }
        heard_as_stated(&b, 1.0, 1.0);
    }
}

/// The same on a network where every ninth frame takes 1.8 ms longer.
fn short_on_a_rough_network(t: f64) -> Fate {
    let rough = match (t * 200.0).round() as i64 % 9 {
        0 => 1_800_000,
        _ => 0,
    };
    match short_of_processor(t) {
        Fate::Comes(late) => Fate::Comes(late.max(rough)),
        other => other,
    }
}

/// A card whose calls come 1.5 ms late but for one in ten: the delay in force is what those
/// few ask for. It still is once the wait held for a desk short of processor is let go of,
/// whichever call that falls on: the sound is at its delay at once, and no frame of the
/// network's usual unrest is late then.
#[test]
fn back_at_the_shorter_wait_the_card_s_own_need_is_still_held() {
    let mut b = plain(stair, 240);
    b.tells = true;
    b.card_late = |call| if call % 10 == 0 { 0 } else { 1_500_000 };
    b.run(22.5, short_on_a_rough_network);
    assert!(b.shared.figures().brief_ms > 0.0);
    let before = b.counters();
    let mut t = 22.5;
    while b.shared.figures().brief_ms > 0.0 {
        assert!(t < 40.0, "still held");
        t += 0.1;
        b.run(t, short_on_a_rough_network);
    }
    b.run(t + 0.2, short_on_a_rough_network);
    let (_, soon) = b.stated();
    b.run(t + 8.0, short_on_a_rough_network);
    let (_, later) = b.stated();
    // (Not short by the 1.5 ms at first, to rise to them in the seconds after.)
    near(soon, later, 5.0, "the delay played right after");
    let after = b.counters();
    assert_eq!(after.late, before.late, "late");
    assert_eq!(after.concealed, before.concealed, "covered");
}

/// A desk that is a little short of processor from the tenth second on, for twelve: it stands
/// still every 400 ms, for 9 ms at first, and after 2.4 s for up to 30.
fn a_little_short(t: f64) -> Fate {
    const STOPS: [i64; 4] = [30, 9, 14, 8];
    let ms = (t * 200.0).round() as i64 * 5 - 10_000;
    if !(0..12_000).contains(&ms) {
        return Fate::Comes(0);
    }
    let stop = match ms / 400 {
        ..6 => 9,
        n => STOPS[n as usize % STOPS.len()],
    };
    Fate::Comes((stop - ms % 400).max(0) * MS)
}

/// The stops too short for the desk to say that it was late are not learned as the network's
/// either, those before the first long one neither: a few seconds after the last late frame
/// what is learned and the delay are what they were. Of a desk that says nothing the same
/// lateness is learned as ever.
#[test]
fn what_a_desk_does_not_say_leaves_no_delay_behind_either() {
    for tells in [true, false] {
        let mut b = plain(stair, 240);
        b.tells = tells;
        b.run(9.9, on_time);
        let before = b.stated().0;
        b.run(21.5, a_little_short);
        assert!(b.part(Part::Network) >= 29 * MS, "{tells}");
        b.run(27.0, a_little_short);
        let figures = b.shared.figures();
        assert_eq!(figures.brief_ms, 0.0, "{tells}");
        let network = if tells { 0.0 } else { 30.0 };
        near(figures.net_learned_ms.into(), network, 0.01, "learned, ms");
        near(
            b.part(Part::Network) as f64,
            network * 1e6,
            1e4,
            "after it, ns",
        );
        if tells {
            near(b.stated().0, before, 1.0, "the delay");
        }
        heard_as_stated(&b, 1.0, 1.0);
    }
}

/// The same with a network that is never quite even: a frame in ten is up to 1.8 ms late, and
/// from the seventh second on 2.5. What was learned of that is not less at any time while the
/// desk is late, nor after it, so nothing is missing once the delay has gone back.
#[test]
fn a_desk_that_is_late_takes_nothing_from_what_the_network_needs() {
    let uneven = |t: f64| {
        let late = match (t * 200.0).round() as i64 % 10 {
            0 if t < 7.0 => 1_800_000,
            0 => 2_500_000,
            _ => 0,
        };
        match a_little_short(t) {
            Fate::Comes(ns) => Fate::Comes(ns.max(late)),
            other => other,
        }
    };
    let mut b = plain(stair, 240);
    b.tells = true;
    b.run(9.9, uneven);
    let learned = |b: &Bench<Plain>| f64::from(b.shared.figures().net_learned_ms);
    let (before, stated) = (learned(&b), b.stated().0);
    near(before, 2.5, 0.05, "learned, ms");
    for half in 20..50 {
        b.run(f64::from(half) / 2.0, uneven);
        let now = learned(&b);
        assert!(now > before - 0.05, "{now} ms at {half} halves");
    }
    assert_eq!(b.shared.figures().brief_ms, 0.0);
    let (covered, holes) = (b.counters().concealed, b.holes());
    b.run(32.0, uneven);
    near(learned(&b), before, 0.05, "after it, ms");
    near(b.stated().0, stated, 3.0, "the delay");
    assert_eq!((b.counters().concealed, b.holes()), (covered, holes));
}

/// The network holds the sound up for 60 ms, once: it is heard late from there, not lost, and
/// four seconds later it is at the delay it had.
#[test]
fn a_single_hiccup_is_waited_for_a_moment_only() {
    let once = |t: f64| {
        let ms = (t * 200.0).round() as i64 * 5 - 7_000;
        Fate::Comes(if (0..60).contains(&ms) {
            (60 - ms) * MS
        } else {
            0
        })
    };
    let mut b = plain(stair, 240);
    b.run(6.9, on_time);
    let (before, jumps) = (b.stated().0, b.jumps());
    b.run(8.0, once);
    near(b.part(Part::Network) as f64, 60e6, 1e4, "for a while, ns");
    assert_eq!(b.counters().late, 0, "all of it can be heard");
    heard_as_stated(&b, 0.7, 1.0);
    b.run(11.5, once);
    near(b.part(Part::Network) as f64, 0.0, 1e4, "after it, ns");
    near(b.stated().0, before, 1.0, "the delay");
    heard_as_stated(&b, 1.0, 1.0);
    // (There and back.)
    assert_eq!(b.jumps(), jumps + 2);
}

/// One late moment in a flow's first second is waited for, and as soon as enough has come
/// without it the delay is let go of at once, with no hole: it is neither held for as long as
/// one that may come back nor made up slowly.
#[test]
fn one_late_moment_at_the_start_is_not_held() {
    let mut b = plain(stair, 240);
    // (The card's own first second is over by then.)
    let late = |t: f64| match t {
        ..3.0 => Fate::Unsent,
        3.3..3.35 => Fate::Comes(20 * MS),
        _ => Fate::Comes(0),
    };
    b.run(4.5, late);
    let (stated, before) = b.stated();
    assert!(before - stated > 500.0, "{before}, wanted {stated}");
    let (jumps, missed) = (b.jumps(), b.missed());
    b.run(5.5, on_time);
    let (stated, after) = b.stated();
    near(after, stated, 1.0, "the delay said to be played");
    assert!(before - after > 500.0, "{before}, then {after}");
    b.run(8.0, on_time);
    heard_as_stated(&b, 1.5, 1.0);
    assert_eq!((b.jumps(), b.missed()), (jumps + 1, missed));
}

/// A lost packet is covered by the codec before its time comes and counted; a long loss
/// fades to silence after the codec's share, and comes back, with no step anywhere and the
/// delay as before.
#[test]
fn lost_packets_are_covered_and_a_long_loss_fades() {
    let mut b = plain(|_| 0.3, 240);
    b.run(3.0, on_time);
    let before = b.stated().0;
    let one = |t: f64| {
        if (t - 3.0).abs() < 0.001 {
            Fate::Lost
        } else {
            Fate::Comes(0)
        }
    };
    b.run(4.0, one);
    assert_eq!((b.counters().lost, b.counters().concealed), (1, 1));
    assert_eq!(b.holes(), 0, "the codec's cover was there in time");
    for ([l, _], _) in b.last(1.0) {
        near(f64::from(*l), 0.3, 0.001, "covered");
    }

    // A hundred frames: half a second.
    let many = |t: f64| {
        if (4.999..5.499).contains(&t) {
            Fate::Lost
        } else {
            Fate::Comes(0)
        }
    };
    b.run(6.5, many);
    assert_eq!((b.counters().lost, b.counters().concealed), (101, 5));
    assert_eq!(b.holes(), 1);
    let silent = b.last(2.0).iter().filter(|h| h.0[0].abs() < 1e-6).count();
    // Half a second less the 20 ms the codec covers and the engine's own fade.
    assert!((21_000..24_000).contains(&silent), "{silent}");
    assert!(b.roughest(2.0) < 0.02, "{}", b.roughest(2.0));
    for ([l, _], _) in b.last(0.5) {
        near(f64::from(*l), 0.3, 0.001, "back");
    }
    near(b.stated().0, before, 1.0, "the delay after it");
}

/// Two channels stay together to the sample, through late packets, losses, a raised delay
/// and a third channel that comes into the mix: the right is the left upside down
/// throughout.
#[test]
fn channels_stay_lined_up() {
    let fate = |t: f64| {
        let frame = (t * RATE / 240.0).round() as i64;
        match (t as i64, frame % 7) {
            (3 | 6, 2) => Fate::Comes(7 * MS),
            (_, 5) if t > 5.0 && t < 5.2 => Fate::Lost,
            _ => Fate::Comes(0),
        }
    };
    let mut b = plain(stair, 240);
    b.run(4.5, fate);
    b.input.offer(&Compiled {
        chans: vec![(1, 1.0, 0.0), (2, 0.0, 1.0), (3, 0.0, 0.0)],
    });
    b.run(9.5, fate);
    for ([l, r], at) in &b.heard {
        assert!((l + r).abs() < 1e-6, "{l} {r} at {at}");
    }
    near(b.part(Part::Network) as f64, 7e6, 1e4, "learned, ns");
    heard_as_stated(&b, 1.5, 1.0);
}

/// A card that is not on the desk's clock: the one converter follows it, nothing runs dry
/// and the delay stays as stated.
#[test]
fn a_card_on_its_own_clock_keeps_the_delay() {
    for ppm in [80.0, -80.0] {
        let mut b = plain(stair, 240);
        b.card_ppm = ppm;
        b.run(10.0, on_time);
        heard_as_stated(&b, 1.5, 3.0);
        assert_eq!(b.holes(), 0, "{ppm}");
    }
}

/// A desk that sent nothing for a while (no phone listened) goes on with the next number:
/// the time it was silent is not taken for lateness.
#[test]
fn a_pause_of_the_desk_is_not_lateness() {
    let mut b = plain(stair, 240);
    b.run(3.0, on_time);
    let before = b.stated().0;
    b.run(6.0, |t| {
        if (2.999..3.999).contains(&t) {
            Fate::Unsent
        } else {
            Fate::Comes(0)
        }
    });
    assert_eq!(b.counters().lost, 0);
    near(b.stated().0, before, 1.0, "the delay after it");
    heard_as_stated(&b, 1.0, 1.0);
}

/// The desk leaves out 15 ms again and again and counts them: each is so many frames lost,
/// covered by the codec, and none of it is taken for lateness.
#[test]
fn a_short_gap_the_desk_counted_is_no_lateness() {
    let mut b = plain(stair, 240);
    b.run(3.0, on_time);
    let before = b.stated().0;
    b.run(9.0, |t| {
        let frame = (t * RATE / 240.0).round() as i64;
        if t < 7.9 && frame % 200 < 3 {
            Fate::Lost
        } else {
            Fate::Comes(0)
        }
    });
    // (Three frames once a second, five times.)
    assert_eq!((b.counters().lost, b.counters().concealed), (15, 15));
    assert_eq!((b.counters().late, b.holes()), (0, 0));
    near(b.part(Part::Network) as f64, 0.0, 1e4, "learned, ns");
    near(b.stated().0, before, 1.0, "the delay after it");
    heard_as_stated(&b, 0.9, 1.0);
}

/// The desk and this machine on the site clock: the time on the network is part of the
/// delay stated, and that is the time from the desk to the ear, to the sample; late packets
/// move nothing but what is learned.
#[test]
fn on_the_site_clock_the_network_s_time_is_stated() {
    let mut b = plain(stair, 240);
    b.site = Some(0);
    b.run(4.0, on_time);
    assert!(b.shared.figures().network_whole);
    near(b.part(Part::Network) as f64, 3e6, 1e4, "the network, ns");
    heard_as_stated(&b, 1.5, 1.0);
    // Most packets late from here on: by the arrivals, the count would move with them.
    b.run(12.0, |t| {
        let frame = (t * RATE / 240.0).round() as i64;
        Fate::Comes(if frame % 50 == 0 { 0 } else { 2 * MS })
    });
    near(b.part(Part::Network) as f64, 5e6, 1e4, "after it, ns");
    heard_as_stated(&b, 1.5, 1.0);
    assert_eq!(b.counters().lost, 0);
}

/// A desk whose site clock is not this one's (its packets come before they were taken): the
/// arrivals are gone by. A clock that is lost on the way is let go of at once; the way here is
/// still counted in, as it was last seen.
#[test]
fn times_of_another_clock_are_not_taken() {
    let mut b = plain(stair, 240);
    b.site = Some(500 * MS);
    b.run(4.0, on_time);
    assert!(!b.shared.figures().network_whole);
    near(b.part(Part::Network) as f64, 0.0, 1e4, "the network, ns");
    heard_as_stated(&b, 1.5, 1.0);
    assert_eq!(b.input.desk_clock().name, "not_believed");
    // The clocks agree from here on: taken after ten seconds of it.
    b.site = Some(0);
    b.run(13.5, on_time);
    assert!(!b.shared.figures().network_whole);
    b.run(15.5, on_time);
    assert!(b.shared.figures().network_whole);
    assert_eq!(b.input.desk_clock().name, "measured");
    b.site = None;
    b.run(15.6, on_time);
    assert!(b.shared.figures().network_whole);
    assert_eq!(b.input.desk_clock().name, "estimated");
}

/// The site's clock goes away while the sound goes on, and is back later. What was learned of
/// the way is kept both times: the delay stays, late frames are still heard, and every sample
/// is heard as long after it was taken as before.
#[test]
fn what_was_learned_stays_when_the_site_s_clock_goes() {
    // Every third packet of one second in four comes 4 ms late.
    let late = |t: f64| {
        let frame = (t * RATE / 240.0).round() as i64;
        let late = t.rem_euclid(4.0) >= 3.0 && frame % 3 == 1;
        Fate::Comes(if late { 4 * MS } else { 0 })
    };
    let mut b = plain(stair, 240);
    b.site = Some(0);
    b.run(10.5, late);
    near(b.part(Part::Network) as f64, 7e6, 1e4, "learned, ns");
    let before = b.stated().0;
    let was = (b.missed(), b.jumps());
    for (site, until, clock) in [
        (None, 11.5, "estimated"),
        (None, 25.5, "estimated"),
        (Some(0), 26.5, "measured"),
        (Some(0), 40.5, "measured"),
    ] {
        b.site = site;
        b.run(until, late);
        assert_eq!(b.input.desk_clock().name, clock, "{until} s");
        assert_eq!((b.missed(), b.jumps()), was, "{until} s");
        near(b.part(Part::Network) as f64, 7e6, 1e4, "still learned, ns");
        near(b.stated().0, before, 1.0, "the delay");
        heard_as_stated(&b, 0.9, 1.0);
    }
}

/// The site's clock goes away while the network has been slow for some seconds, and it is quick
/// again a second later: the delay stays as it was, and so does every sample's time.
#[test]
fn a_clock_that_goes_while_the_network_is_slow_leaves_no_delay_behind() {
    // All packets 5 ms later, for two seconds and then for four and a half.
    let slow = |t: f64| {
        let late = (4.999..7.0).contains(&t) || (14.999..19.5).contains(&t);
        Fate::Comes(if late { 5 * MS } else { 0 })
    };
    let mut b = plain(stair, 240);
    b.site = Some(0);
    b.run(18.5, slow);
    near(b.part(Part::Network) as f64, 8e6, 1e4, "learned, ns");
    let before = b.stated().0;
    let was = (b.missed(), b.jumps());
    b.site = None;
    for until in [19.4, 20.5, 22.0, 30.0] {
        b.run(until, slow);
        assert_eq!(b.input.desk_clock().name, "estimated", "{until} s");
        assert_eq!((b.missed(), b.jumps()), was, "{until} s");
        near(b.part(Part::Network) as f64, 8e6, 1e4, "still learned, ns");
        near(b.stated().0, before, 1.0, "the delay");
        heard_as_stated(&b, 0.8, 1.0);
    }
}

/// A desk whose site clock is too old for 5 s and then right: by 150 ms, which may be a slow
/// way at first, and by a second, which can't be. Neither is believed by then, and the time it
/// is off by is in no delay. Once it is believed again its sound is heard at the delay it has
/// with a clock that was right, and as stated.
#[test]
fn after_the_desk_s_clock_is_set_the_delay_is_the_usual_one() {
    let mut right = plain(stair, 240);
    right.site = Some(0);
    right.run(8.0, on_time);
    let usual = right.stated().0;
    for off_ms in [150, 1_000] {
        let mut b = plain(stair, 240);
        b.site = Some(0);
        b.desk_off = -off_ms * MS;
        b.run(5.0, on_time);
        assert!(!b.shared.figures().network_whole, "{off_ms} ms");
        near(b.part(Part::Network) as f64, 0.0, 1e4, "while wrong, ns");
        b.desk_off = 0;
        b.run(18.0, on_time);
        assert!(b.shared.figures().network_whole, "{off_ms} ms");
        near(b.part(Part::Network) as f64, 3e6, 1e4, "the network, ns");
        near(b.stated().0, usual, 1.0, "the usual delay");
        heard_as_stated(&b, 1.0, 1.0);
    }
}

/// The same with a desk's clock that is set back: its times say that its sound is slower to
/// come, and the count goes on. And then right again.
#[test]
fn a_desk_s_clock_that_is_set_back_leaves_no_delay_behind() {
    let mut b = plain(stair, 240);
    b.site = Some(0);
    b.run(4.0, on_time);
    let usual = b.stated().0;
    b.desk_off = -100 * MS;
    b.run(7.0, on_time);
    near(b.part(Part::Network) as f64, 103e6, 1e4, "set back, ns");
    b.desk_off = 0;
    b.run(10.0, on_time);
    near(b.part(Part::Network) as f64, 3e6, 1e4, "right again, ns");
    near(b.stated().0, usual, 1.0, "the usual delay");
    heard_as_stated(&b, 1.0, 1.0);
}

/// All packets 5 ms later for two seconds in every ten: that is a busy network and not
/// another clock. The second time it is learned; from then on the delay stays, nothing is
/// covered, and every sample is heard as long after it was taken as the one before.
#[test]
fn a_busy_network_is_learned_and_the_sound_goes_on() {
    let busy = |t: f64| {
        let late = t >= 9.999 && (t + 0.001).rem_euclid(10.0) < 2.0;
        Fate::Comes(if late { 5 * MS } else { 0 })
    };
    let mut b = plain(stair, 240);
    b.run(10.0, busy);
    let before = b.stated().0;
    b.run(23.0, busy);
    let counts = |b: &Bench<Plain>| {
        let c = b.counters();
        (c.concealed, c.late, b.holes(), b.jumps())
    };
    let learned = counts(&b);
    b.run(45.0, busy);
    assert_eq!(b.input.fit.restarts(), 0);
    assert_eq!(counts(&b), learned);
    near(b.part(Part::Network) as f64, 5e6, 1e4, "learned, ns");
    near(b.stated().0, before + 240.0, 1.0, "the delay");
    heard_as_stated(&b, 20.0, 1.0);
}

/// The desk's clock is set by half a second, ahead and back again, while its count is laid
/// by the arrivals: its frames come as before, so its count takes no notice, and neither does
/// the sound.
#[test]
fn a_desk_clock_that_is_set_moves_nothing_that_goes_by_arrivals() {
    let mut b = plain(stair, 240);
    b.run(4.0, on_time);
    let before = b.stated().0;
    let was = (b.missed(), b.jumps());
    for (set_by, until) in [(500 * MS, 6.0), (0, 8.0)] {
        b.set_by = set_by;
        b.run(until, on_time);
        assert_eq!((b.missed(), b.jumps()), was, "{set_by}");
        assert_eq!(b.input.fit.restarts(), 0, "{set_by}");
        near(b.stated().0, before, 1.0, "the delay after it");
        heard_as_stated(&b, 1.9, 1.0);
    }
}

/// A desk whose clock is wrong from the beginning, too old or ahead, with the usual ceiling
/// and with a short fixed wait: no frame is missed, the delay is the one its real way needs,
/// and the state names the clock and what it is off by.
#[test]
fn a_desk_s_wrong_clock_is_named_and_its_sound_is_heard() {
    for (wait, network) in [
        (NetWait::Ceiling(95 * MS), 0.0),
        (NetWait::Fixed(10 * MS), 10e6),
    ] {
        for old_ms in [20, 100, 150, 250, -20] {
            let what = format!("{old_ms} ms old, {wait:?}");
            let mut b = plain_waiting(wait, stair, 240);
            (b.site, b.trip) = (Some(0), Some(2 * TRANSIT));
            b.desk_off = -old_ms * MS;
            b.run(12.0, on_time);
            assert_eq!(b.missed(), 0, "{what}");
            assert!(!b.shared.figures().network_whole, "{what}");
            near(b.part(Part::Network) as f64, network, 1e4, &what);
            heard_as_stated(&b, 5.0, 1.0);
            let clock = b.input.desk_clock();
            assert_eq!(
                (clock.name, clock.way_or_ns),
                ("not_believed", None),
                "{what}"
            );
            let off = clock.off_ns.unwrap() as f64;
            near(off, (old_ms * MS + TRANSIT) as f64, 1e4, &what);
        }
    }
}

/// The desk's clock is set back by more than is waited for, in the middle of the sound: it
/// goes on with one cross-fade at the most, by the arrivals, and with one more by the desk's
/// times when they have been right again for ten seconds.
#[test]
fn a_clock_set_back_further_than_is_waited_silences_nothing() {
    for wait in [NetWait::Ceiling(95 * MS), NetWait::Fixed(10 * MS)] {
        let mut b = plain_waiting(wait, flat, 240);
        (b.site, b.trip) = (Some(0), Some(2 * TRANSIT));
        b.run(4.0, on_time);
        assert_eq!(b.input.desk_clock().name, "measured", "{wait:?}");
        let missed = b.missed();
        for (off, until, name) in [(-150 * MS, 12.0, "not_believed"), (0, 26.0, "measured")] {
            b.desk_off = off;
            let from = b.asked as f64 / RATE;
            b.run(until, on_time);
            assert_eq!(b.input.desk_clock().name, name, "{wait:?}");
            assert_eq!(b.missed(), missed, "{name}, {wait:?}");
            let silent = b.silent(until - from - 0.01);
            assert!(silent <= FADE, "{silent}: {name}, {wait:?}");
        }
    }
}

/// A clock that is right, and a fixed wait shorter than the way here: by the desk's times
/// every frame would come too late. It is heard by the arrivals, and the state says that it
/// may as well be the way.
#[test]
fn a_wait_shorter_than_the_way_is_heard_by_the_arrivals() {
    for trip in [None, Some(2 * TRANSIT)] {
        let mut b = plain_waiting(NetWait::Fixed(2 * MS), stair, 240);
        (b.site, b.trip) = (Some(0), trip);
        b.run(6.0, on_time);
        assert_eq!(b.missed(), 0, "{trip:?}");
        near(b.part(Part::Network) as f64, 2e6, 1.0, "waited, ns");
        heard_as_stated(&b, 3.0, 1.0);
        let clock = b.input.desk_clock();
        assert_eq!(clock.name, "not_believed", "{trip:?}");
        // (With the safety, less what decoding takes.)
        assert_eq!(clock.way_or_ns, Some(2_200_000), "{trip:?}");
    }
}

/// The desk's times step back and on by a few milliseconds while its frames come as evenly as
/// before: whether they are believed or not, and however long is waited, no frame is missed
/// and nothing is silent for longer than one cross-fade takes.
#[test]
fn small_steps_of_the_desk_s_times_silence_nothing() {
    let ceiling = NetWait::Ceiling(95 * MS);
    let cases = [
        (NetWait::Auto, 0),
        (ceiling, 0),
        (NetWait::Fixed(10 * MS), 0),
        // (Not believed all along.)
        (ceiling, -150 * MS),
    ];
    for (wait, off) in cases {
        for step_ms in [2, 5, 10, 15, 19, 25] {
            let mut b = plain_waiting(wait, flat, 240);
            (b.site, b.trip) = (Some(0), Some(2 * TRANSIT));
            b.desk_off = off;
            b.run(5.0, on_time);
            let believed = b.input.desk_clock().name == "measured";
            assert_eq!(believed, off == 0, "{wait:?}");
            let missed = b.missed();
            for (i, by_ms) in [-step_ms, 0, step_ms, 0].into_iter().enumerate() {
                let what = format!("{by_ms} of {step_ms} ms, {off} ns off, {wait:?}");
                b.desk_off = off + by_ms * MS;
                b.run(8.0 + 3.0 * i as f64, on_time);
                assert_eq!(b.missed(), missed, "{what}");
                let silent = b.silent(2.99);
                assert!(silent <= FADE, "{silent}: {what}");
            }
        }
    }
}

/// A step back that can be waited for is not heard at all: the delay grows by it as the
/// place does, and no sound moves.
#[test]
fn a_small_step_back_moves_no_sound() {
    let mut b = plain(stair, 240);
    b.site = Some(0);
    b.run(4.0, on_time);
    let (was, jumps) = (b.stated().0, b.jumps());
    b.desk_off = -10 * MS;
    b.run(6.0, on_time);
    assert_eq!((b.missed(), b.jumps()), (0, jumps));
    near(b.part(Part::Network) as f64, 13e6, 1e4, "the network, ns");
    near(b.stated().0, was + 480.0, 1.0, "by the desk's times");
    // (By the bench's own time, which the desk's lies behind: as long as before.)
    let (least, most) = b.real(1.995);
    near(least, was, 1.0, "the least real delay");
    near(most, was, 1.0, "the most real delay");
}

/// The network gets slower by as much, and the desk's times go on: that is lateness as it
/// always was, and no step. It is learned and stays in the delay.
#[test]
fn a_slower_network_is_no_step_of_the_clock() {
    let mut b = plain(stair, 240);
    (b.site, b.trip) = (Some(0), Some(2 * TRANSIT));
    b.run(4.0, on_time);
    let (missed, lines) = (b.missed(), b.input.lines);
    b.run(12.0, |t| Fate::Comes(if t < 3.999 { 0 } else { 5 * MS }));
    assert_eq!(b.input.lines, lines);
    assert!(b.missed() > missed, "missed until it was learned");
    near(b.part(Part::Network) as f64, 8e6, 1e4, "learned, ns");
    assert_eq!(b.input.desk_clock().name, "measured");
    heard_as_stated(&b, 3.0, 1.0);
}

/// A desk whose clock is off by 50 parts in a million: followed, with no break and at the
/// delay stated.
#[test]
fn a_desk_on_its_own_clock_is_followed() {
    for ppm in [50.0, -50.0] {
        let mut b = plain(stair, 240);
        b.desk_ppm = ppm;
        b.run(5.0, on_time);
        let jumps = b.jumps();
        b.run(20.0, on_time);
        near(b.input.fit.ppm(), ppm, 1.0, "the drift found");
        assert_eq!((b.input.fit.restarts(), b.holes()), (0, 0), "{ppm}");
        assert_eq!(b.jumps(), jumps, "{ppm}");
        let (stated, played) = b.stated();
        near(played, stated, 3.0, "the delay played");
    }
}

/// One packet a second 4 ms late: that much is learned, and most come long before.
fn now_and_then(t: f64) -> Fate {
    let frame = (t * RATE / 240.0).round() as i64;
    Fate::Comes(if frame % 200 == 100 { 4 * MS } else { 0 })
}

/// A fixed wait for the network, and a ceiling lower than what is learned: neither grows for
/// the frames that come later, which are counted, and what would be waited by itself is told
/// all the same. The fixed one is in force from the beginning.
#[test]
fn a_set_wait_for_the_network_never_grows() {
    for wait in [NetWait::Fixed(2 * MS), NetWait::Ceiling(2 * MS)] {
        let mut b = plain_waiting(wait, stair, 240);
        b.run(0.5, on_time);
        let first = b.part(Part::Network);
        let fixed = wait == NetWait::Fixed(2 * MS);
        near(
            first as f64,
            if fixed { 2e6 } else { 0.0 },
            1e4,
            "first, ns",
        );
        b.run(6.0, now_and_then);
        let (stated, late, jumps) = (b.stated().0, b.counters().late, b.jumps());
        b.run(12.0, now_and_then);
        assert_eq!(b.part(Part::Network), 2 * MS, "{wait:?}");
        near(b.stated().0, stated, 0.5, "the delay");
        assert_eq!(b.jumps(), jumps, "{wait:?}");
        assert!(b.counters().late >= late + 5, "{wait:?}");
        let figures = b.shared.figures();
        near(f64::from(figures.net_ms), 2.0, 0.01, "in force, ms");
        near(f64::from(figures.net_learned_ms), 4.0, 0.05, "learned, ms");
    }
}

/// The thread that has lost frames covered wakes too late: they are covered by the codec
/// all the same, and the engine's own cover is never needed. By half a millisecond on a
/// network that is late now and then; by less on one that never is, where there is only the
/// safety to do it in.
#[test]
fn a_thread_that_wakes_late_still_has_the_codec_cover() {
    type Network = fn(f64) -> Fate;
    let cases: [(Network, i64); 2] = [(now_and_then, MS / 2), (on_time, 150_000)];
    for (network, wakes_late) in cases {
        let mut b = plain(stair, 240);
        b.wakes_late = Some(wakes_late);
        b.run(6.0, network);
        let (was, holes) = (b.counters(), b.holes());
        b.run(9.5, |t| {
            let frame = (t * RATE / 240.0).round() as i64;
            if frame % 37 == 5 {
                Fate::Lost
            } else {
                network(t)
            }
        });
        b.run(9.7, network);
        let c = b.counters();
        let lost = c.lost - was.lost;
        assert!(lost > 15, "{lost}");
        assert_eq!(c.concealed - was.concealed, lost, "by the codec");
        assert_eq!(b.holes(), holes, "by the engine");
        assert_eq!(c.late, was.late);
    }
}

/// A frame that comes after its cover was made: before its time it is heard itself, and
/// nothing is counted; after its time the cover stays, and it is counted late.
#[test]
fn a_frame_takes_its_cover_s_place_until_its_time() {
    let only = |frame: i64, late: i64| {
        move |t: f64| {
            let here = (t * RATE / 240.0).round() as i64 == frame;
            Fate::Comes(if here { late } else { 0 })
        }
    };
    let mut b = plain(stair, 240);
    b.wakes_late = Some(0);
    b.run(6.0, now_and_then);
    near(b.part(Part::Network) as f64, 4e6, 1e4, "learned, ns");
    let (was, holes) = (b.counters(), b.holes());
    b.most_covered = was.concealed;
    // Covered at 3.3 ms, here at 4, wanted at 4.3.
    b.run(6.9, only(1_300, 4 * MS));
    assert_eq!(b.most_covered, was.concealed + 1, "it was covered");
    let c = b.counters();
    assert_eq!((c.concealed, c.late), (was.concealed, was.late));
    assert_eq!(b.holes(), holes);
    heard_as_stated(&b, 0.8, 1.0);
    for w in b.last(0.8).windows(2) {
        let step = w[1].0[0] - w[0].0[0];
        // (The stair does not fall in this time.)
        assert!(step.abs() < 1e-4, "{w:?}");
    }
    // Here at 4.6 ms.
    b.run(7.9, only(1_500, 4_600_000));
    let c = b.counters();
    assert_eq!((c.concealed, c.late), (was.concealed + 1, was.late + 1));
    assert_eq!(b.holes(), holes);
}

/// A single frame a little later than was learned: with a share of the wait on top it is heard,
/// with the fixed room alone it comes too late. A fixed wait, and a ceiling that leaves nothing,
/// have that room alone.
#[test]
fn a_frame_a_little_later_than_learned_is_heard_with_a_share_on_top() {
    let run = |share: u32, wait: NetWait| {
        let mut b = plain_sharing(share, wait, stair, 240);
        b.wakes_late = Some(0);
        b.run(6.0, now_and_then);
        near(b.part(Part::Network) as f64, 4e6, 1e4, "waited, ns");
        let (was, safety) = (b.missed(), b.part(Part::Safety));
        b.run(6.9, |t| {
            let here = (t * RATE / 240.0).round() as i64 == 1_300;
            Fate::Comes(if here { 4_350_000 } else { 0 })
        });
        heard_as_stated(&b, 0.3, 1.0);
        (b.missed() - was, safety)
    };
    // (Of the 4 ms that were learned; the frame's 5 ms are not counted.)
    assert_eq!(run(15, NetWait::Auto), (0, 600_000));
    for (share, wait) in [
        (0, NetWait::Auto),
        (15, NetWait::Fixed(4 * MS)),
        (15, NetWait::Ceiling(4 * MS)),
    ] {
        let (missed, safety) = run(share, wait);
        assert!(missed > 0, "{share}, {wait:?}");
        assert_eq!(safety, 300_000, "{share}, {wait:?}");
    }
}

/// The same with the flow's own codec: a frame that takes its cover's place joins the sound
/// before it and the sound after it.
#[test]
fn a_coded_frame_takes_its_cover_s_place() {
    fn tone(n: i64) -> f32 {
        (0.5 * (std::f64::consts::TAU * 1_000.0 * n as f64 / RATE).sin()) as f32
    }
    let coder = || -> Coder {
        let mut enc = crate::codec::Encoder::new(240, crate::BITRATE).unwrap();
        Box::new(move |pcm: &[f32]| enc.encode(pcm).unwrap().to_vec())
    };
    let mut b: Bench<crate::codec::Decoder> = Bench::new(tone, 240, vec![coder(), coder()]);
    b.wakes_late = Some(0);
    b.run(6.45, now_and_then);
    let was = b.counters().concealed;
    b.most_covered = was;
    b.run(6.6, now_and_then);
    assert_eq!((b.most_covered, b.counters().concealed), (was + 1, was));
    let delay = b.stated().1 + TRANSIT_SAMPLES;
    let (mut signal, mut error) = (0.0, 0.0);
    for ([l, _], at) in b.last(0.15) {
        let want = 0.5 * (std::f64::consts::TAU * 1_000.0 * (at - delay) / RATE).sin();
        signal += want * want;
        error += (f64::from(*l) - want).powi(2);
    }
    let snr = 10.0 * (signal / error).log10();
    assert!(snr > 15.0, "{snr:.1} dB");
}

/// Channels that add up to more than full scale leave under the last stage's ceiling, turned
/// down and not cut.
#[test]
fn a_loud_mix_is_held_under_the_ceiling() {
    fn loud(n: i64) -> f32 {
        (0.9 * (std::f64::consts::TAU * 500.0 * n as f64 / RATE).sin()) as f32
    }
    let mut b = plain(loud, 240);
    b.input.offer(&Compiled {
        chans: vec![(1, 2.0, 0.0), (2, 0.0, 1.0)],
    });
    b.run(3.0, on_time);
    let ceiling = 10f32.powf(-1.0 / 20.0);
    let top = |side: usize| {
        let heard = b.last(1.0).iter().map(|h| h.0[side].abs());
        heard.fold(0.0, f32::max)
    };
    assert!(top(0) <= ceiling + 1e-6 && top(0) > 0.8, "{}", top(0));
    // (Both sides turned down together: the picture stays.)
    assert!((top(1) - top(0) / 2.0).abs() < 0.01, "{}", top(1));
    let stats = b.out.last.stats();
    assert!(stats.limited > 0 && stats.cut == 0, "{stats:?}");
}

/// A packet that comes twice counts once; a flow let go is silent at once, and the next one
/// is heard with its delay.
#[test]
fn a_flow_let_go_is_silent_and_the_next_is_heard() {
    let mut b = plain(stair, 240);
    b.run(2.0, on_time);
    let again = Audio {
        flow: 1,
        layout: 1,
        seq: b.seq.wrapping_sub(1),
        time: 0,
        frame_samples: 240,
        part: 0,
        parts: 1,
        flags: 0,
        entries: vec![Entry {
            id: 1,
            data: vec![0; 960],
        }],
    };
    let now = b.card_time(b.asked);
    b.input.arrived(&again, now, None);
    let twice = b.counters().duplicates;
    b.input.arrived(&again, now, None);
    assert_eq!(b.counters().duplicates, twice + 1);

    b.input.begin_again();
    let mut block = [9.0f32; 2 * BLOCK];
    b.out.block(&mut block, now, LATENCY);
    assert!(block.iter().all(|x| *x == 0.0));
    b.asked += BLOCK as i64;
    b.run(5.0, on_time);
    heard_as_stated(&b, 1.0, 1.0);
}

/// The flow's own codec: a tone comes out at the place the stated delay says, the coder's
/// look-ahead counted in, and a lost frame is covered with sound.
#[test]
fn the_flows_codec_is_counted_in() {
    fn tone(n: i64) -> f32 {
        (0.5 * (std::f64::consts::TAU * 1_000.0 * n as f64 / RATE).sin()) as f32
    }
    let coder = || -> Coder {
        let mut enc = crate::codec::Encoder::new(240, crate::BITRATE).unwrap();
        Box::new(move |pcm: &[f32]| enc.encode(pcm).unwrap().to_vec())
    };
    let mut b: Bench<crate::codec::Decoder> = Bench::new(tone, 240, vec![coder(), coder()]);
    b.run(4.0, on_time);
    near(b.part(Part::Source) as f64, 7.5e6, 1.0, "the coder's part");
    let delay = b.stated().1 + TRANSIT_SAMPLES;
    let (mut signal, mut error) = (0.0, 0.0);
    for ([l, _], at) in b.last(1.0) {
        let want = 0.5 * (std::f64::consts::TAU * 1_000.0 * (at - delay) / RATE).sin();
        signal += want * want;
        error += (f64::from(*l) - want).powi(2);
    }
    let snr = 10.0 * (signal / error).log10();
    // (One sample off would be 18 dB.)
    assert!(snr > 20.0, "{snr:.1} dB");

    b.run(5.0, |t| {
        if (t - 4.5).abs() < 0.001 {
            Fate::Lost
        } else {
            Fate::Comes(0)
        }
    });
    assert_eq!((b.counters().lost, b.counters().concealed), (1, 1));
    // Every 5 ms of it has the tone in it.
    for piece in b.last(0.9).chunks(240) {
        let top = piece.iter().map(|h| h.0[0].abs()).fold(0.0, f32::max);
        assert!(top > 0.2, "{top}");
    }
}

/// Frames that come after the ones behind them: the codec has covered each by then, in time,
/// and it is counted late, not lost.
#[test]
fn a_frame_overtaken_by_the_next_is_covered() {
    let fate = |t: f64| {
        let frame = (t * RATE / 240.0).round() as i64;
        Fate::Comes(if frame % 7 == 3 { 7 * MS } else { 0 })
    };
    let mut b = plain(stair, 240);
    b.run(6.0, fate);
    let (was, holes) = (b.counters(), b.holes());
    b.run(9.0, fate);
    let c = b.counters();
    // (Every seventh of 600.)
    assert_eq!((c.concealed - was.concealed, c.late - was.late), (86, 86));
    assert_eq!((c.lost, b.holes()), (0, holes));
}

/// A frame in two packets of which one is lost: the channel in it is covered, the other is
/// not, and it counts as half a frame's loss.
#[test]
fn a_frame_s_lost_packet_is_covered_alone() {
    let mut b = plain(|_| 0.3, 240);
    let packet = |seq: u32, part: u8| Audio {
        flow: 1,
        layout: 1,
        seq,
        time: u64::from(seq) * 5_000_000,
        frame_samples: 240,
        part,
        parts: 2,
        flags: 0,
        entries: vec![Entry {
            id: u16::from(part) + 1,
            data: [0.3f32; 240].iter().flat_map(|x| x.to_le_bytes()).collect(),
        }],
    };
    for seq in 0..10 {
        for part in 0..2 {
            if (seq, part) != (6, 1) {
                let now = START + Ns::from(seq) * 5_000_000;
                b.input.arrived(&packet(seq, part), now, None);
            }
        }
    }
    let (loss, c) = b.input.figures();
    assert_eq!((c.packets, c.concealed, c.lost), (19, 1, 0));
    // (Half of a two-hundredth, less what the frames since have taken off it.)
    near(f64::from(loss), 0.0025, 1e-4, "the loss");
}

/// A desk that counts from somewhere else: another flow, heard with its own delay.
#[test]
fn a_count_that_jumps_far_begins_afresh() {
    let mut b = plain(stair, 240);
    b.run(2.0, on_time);
    assert_eq!(b.counters().restarts, 0);
    b.seq = b.seq.wrapping_add(5_000);
    b.run(5.0, on_time);
    let c = b.counters();
    assert_eq!((c.restarts, c.lost), (1, 0));
    heard_as_stated(&b, 1.0, 1.0);
}

/// The card's side waits for no lock: with both it shares taken, a block is made by what was
/// told last, and a mix offered meanwhile is played from the next one on.
#[test]
fn the_card_s_side_waits_for_no_lock() {
    let mut b = plain(stair, 240);
    b.run(3.0, on_time);
    b.input.offer(&Compiled {
        chans: vec![(1, 0.0, 0.0), (2, 0.0, 1.0)],
    });
    let shared = b.shared.clone();
    let taken = (shared.told.lock_ok(), shared.hand.lock_ok());
    let now = b.card_time(b.asked);
    let mut block = [9.0f32; 2 * BLOCK];
    b.out.block(&mut block, now, LATENCY);
    drop(taken);
    b.asked += BLOCK as i64;
    // (The stair is near its top then.)
    assert!(block[0] > 0.3 && block[0] < 0.4, "{}", block[0]);
    b.run(3.5, on_time);
    let (mut left, mut right) = (0.0f32, 0.0f32);
    for ([l, r], _) in b.last(0.2) {
        left = left.max(l.abs());
        right = right.max(r.abs());
    }
    assert!(left < 1e-3 && right > 0.05, "{left} {right}");
}

/// What a mix needs is made where it is offered, and what the card's side lets go of is
/// left there to be freed. A channel it has goes on as it is; one of a mix it never took
/// goes on in the next.
#[test]
fn a_mix_is_made_and_freed_off_the_card_s_side() {
    // Each channel, and whether its voice is there.
    fn ids(slots: &[Slot]) -> Vec<(u16, bool)> {
        slots.iter().map(|s| (s.id, s.voice.is_some())).collect()
    }
    fn mix(ids: &[u16]) -> Compiled {
        Compiled {
            chans: ids.iter().map(|id| (*id, 1.0, 1.0)).collect(),
        }
    }
    let mut b = plain(stair, 240);
    b.run(0.5, on_time);
    assert_eq!(ids(&b.out.mixer.slots), [(1, true), (2, true)]);
    // Channel 1 out, 3 in.
    b.input.offer(&mix(&[2, 3]));
    {
        let hand = b.shared.hand.lock_ok();
        assert!(hand.spent.is_none(), "freed at the offer");
        assert_eq!(ids(hand.next.as_ref().unwrap()), [(2, false), (3, true)]);
    }
    b.run(0.6, on_time);
    assert_eq!(ids(&b.out.mixer.slots), [(2, true), (3, true)]);
    {
        let hand = b.shared.hand.lock_ok();
        assert!(hand.next.is_none());
        assert_eq!(ids(hand.spent.as_ref().unwrap()), [(1, true), (2, false)]);
    }
    // Two before it takes one: 4 is made and freed here, 5 is handed on.
    b.input.offer(&mix(&[2, 3, 4, 5]));
    b.input.offer(&mix(&[2, 3, 5]));
    {
        let hand = b.shared.hand.lock_ok();
        let next = ids(hand.next.as_ref().unwrap());
        assert_eq!(next, [(2, false), (3, false), (5, true)]);
    }
    b.run(0.7, on_time);
    assert_eq!(ids(&b.out.mixer.slots), [(2, true), (3, true), (5, true)]);
}

/// A channel that leaves the mix in the middle of its sound glides to silence as one that is
/// turned down does, and is let go of then. The one that stays is played to the bit as if
/// nothing had happened.
#[test]
fn a_channel_that_leaves_the_mix_does_so_without_a_step() {
    fn tone(n: i64) -> f32 {
        ((n as f64 * std::f64::consts::TAU / 480.0).sin() * 0.5) as f32
    }
    let run = |leaves: bool| {
        let mut b = plain(tone, 240);
        b.run(2.003, on_time);
        if leaves {
            b.input.offer(&Compiled {
                chans: vec![(2, 0.0, 1.0)],
            });
        }
        b.run(3.0, on_time);
        b
    };
    let (left, always) = (run(true), run(false));
    let other = (left.heard.iter().zip(&always.heard)).position(|(a, b)| a.0[1] != b.0[1]);
    assert_eq!(other, None, "the one that stays");
    // (The tone's own steps are 0.0066, and the glide's 0.0021 at the most.)
    let step = left.roughest(1.2);
    assert!(step < 0.012, "a step of {step}");
    assert!(always.last(0.1).iter().any(|w| w.0[0].abs() > 0.4));
    assert!(left.last(0.1).iter().all(|w| w.0[0] == 0.0));
    assert_eq!(left.holes(), 0);
    let hand = left.shared.hand.lock_ok();
    let spent = hand.spent.as_ref().expect("handed back");
    assert_eq!(spent.iter().filter(|s| s.voice.is_some()).count(), 1);
}

/// The app's figures: a frame of 5 ms is counted in the first, none in the wait for the
/// network, and one past any is held to what the rings are made for.
#[test]
fn the_app_s_buffer_is_held_to_what_the_rings_take() {
    let of = |buffer_ms: f32, net_wait: NetWait| {
        let s = TimedSettings::of(&Config {
            buffer_ms,
            net_wait,
            ..Config::default()
        });
        (s.learn.first_ns, s.learn.wait, s.ring())
    };
    let (first, wait, _) = of(15.0, Config::default().net_wait);
    assert_eq!((first, wait), (10 * MS, NetWait::Ceiling(95 * MS)));
    let longest = 2 * 48_000 + 14_400;
    for (net_wait, held) in [
        (NetWait::Auto, NetWait::Ceiling(1_000 * MS)),
        (NetWait::Ceiling(i64::MAX), NetWait::Ceiling(1_000 * MS)),
        (NetWait::Fixed(i64::MAX), NetWait::Fixed(1_000 * MS)),
    ] {
        assert_eq!(of(1e9, net_wait), (1_000 * MS, held, longest));
    }
    let (first, wait, _) = of(0.0, NetWait::Fixed(0));
    assert_eq!((first, wait), (0, NetWait::Fixed(0)));
}

/// A card whose buffer ran empty for 40 ms, three times: the mix is heard at its delay again
/// each time, and not later by what was lost.
#[test]
fn a_card_that_ran_empty_does_not_add_to_the_delay() {
    let mut b = plain(stair, 240);
    b.run(4.0, on_time);
    let before = b.stated().0;
    for time in 1..=3 {
        b.card_lost += 40 * MS;
        b.shared.fault.store(true, Ordering::Relaxed);
        b.run(4.0 + 2.0 * f64::from(time), on_time);
        near(b.stated().0, before, 1.0, "the delay wanted");
        heard_as_stated(&b, 1.5, 1.0);
    }
}

/// A moment after a channel's sound began the mix goes back to before its beginning, to a
/// longer delay: that is no hole. One in the sound itself is.
#[test]
fn a_beginning_that_is_mixed_again_is_no_hole() {
    let (mut writer, reader) = ring(1 << 14);
    let voice = Voice {
        reader,
        conceal: Conceal::new(crate::RATE, Default::default()),
        now: (1.0, 1.0),
        step: (0.0, 0.0),
        left: 0,
        heard: false,
    };
    let mut mixer = Mixer {
        slots: vec![Slot {
            id: 1,
            gains: (1.0, 1.0),
            voice: Some(voice),
        }],
        before: None,
        left: ring(1 << 14).0,
        right: ring(1 << 14).0,
        next: None,
        missing: false,
        holes: 0,
        gaps: Vec::with_capacity(PIECE / 2 + 2),
        one: [0.0; PIECE],
        l: [0.0; PIECE],
        r: [0.0; PIECE],
    };
    writer.write(10_000, &[0.5; 2_000]);
    writer.write(12_100, &[0.5; 900]);
    mixer.mix(9_900, 11_000);
    assert_eq!(mixer.holes, 0);
    mixer.next = None;
    mixer.mix(5_000, 11_000);
    assert_eq!(mixer.holes, 0, "before its beginning");
    mixer.mix(11_000, 13_000);
    assert_eq!(mixer.holes, 1, "a hole of 100 samples");
}
