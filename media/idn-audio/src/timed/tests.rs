//! A playback on the engine's ends in pretend time: a source whose clock is wrong for a
//! while and then right, and what is counted as missing.

use super::*;
use idn_sound::counted::Counted;
use idn_sound::unheard::Unheard;

const RATE: u32 = 48_000;
const MS: i64 = 1_000_000;
/// The source's block and the card's, in samples, and the shorter's length.
const BLOCK: usize = 240;
const CARD: usize = 480;
const BLOCK_NS: Ns = 5_000_000;
const SITE: Clock = Clock::Site(7);
/// The pretend time at which a run begins.
const START: Ns = 1_000_000_000_000;

/// A source of a constant sound, a network that takes 2 ms, and a card.
struct Rig {
    end: TimedIn,
    out: TimedOut,
    /// Blocks sent so far, one every 5 ms.
    sent: i64,
    /// How long the card says it holds what it is given.
    latency: i64,
    /// What the card played last, its first channel.
    tape: Vec<f32>,
}

impl Rig {
    fn new() -> Self {
        Self::dead_after(LearnSettings::default().dead_ns)
    }

    /// The same with another setting of when a network was dead for a moment.
    fn dead_after(ns: i64) -> Self {
        let (end, out) = ends(RATE, 1);
        let end = end.dead_after(ns);
        Self {
            end,
            out,
            sent: 0,
            latency: 5 * MS,
            tape: Vec::new(),
        }
    }

    /// `ms` of sound numbered `behind_ns` too old, played by the card. `None`: the source
    /// is silent and the card plays on.
    fn run(&mut self, ms: i64, behind_ns: Option<i64>) {
        for _ in 0..ms / 5 {
            let full = START + Ns::from(self.sent + 1) * BLOCK_NS;
            if let Some(behind) = behind_ns {
                let first = (START / 1_000_000_000) as i64 * i64::from(RATE)
                    + self.sent * BLOCK as i64
                    - behind * i64::from(RATE / 1_000) / MS;
                let account = Account::taken(first, RATE, SITE).after(BLOCK_NS as u32);
                let now = full + Ns::from(2 * MS);
                self.end
                    .arrived_at(&account, &[vec![0.25f32; BLOCK]], now, SITE);
            }
            self.sent += 1;
            if self.sent % 2 == 0 {
                let mut mix = vec![0.0f32; CARD];
                let now = full + Ns::from(3 * MS);
                self.out.add_at(&mut mix, 1, self.latency, now, SITE);
                self.tape.extend(mix);
            }
        }
    }

    /// The network holds this many blocks and brings them with the last of them.
    fn hold_up(&mut self, blocks: i64) {
        self.held(blocks, false);
    }

    /// They all come in time, and lie here until the last of them is there.
    fn lay_up(&mut self, blocks: i64) {
        self.held(blocks, true);
    }

    fn held(&mut self, blocks: i64, here: bool) {
        let first = (START / 1_000_000_000) as i64 * i64::from(RATE);
        for block in 0..blocks {
            if block + 1 == blocks {
                let now = START + Ns::from(self.sent + 1) * BLOCK_NS + Ns::from(2 * MS);
                for sent in self.sent - block..=self.sent {
                    let account = Account::taken(first + sent * BLOCK as i64, RATE, SITE)
                        .after(BLOCK_NS as u32);
                    if here {
                        self.end.lay_here((self.sent - sent) * BLOCK_NS as i64);
                    }
                    self.end
                        .arrived_at(&account, &[vec![0.25f32; BLOCK]], now, SITE);
                }
            }
            self.run(5, None);
        }
    }

    fn missing(&self) -> u64 {
        self.end.shared.missing.load(Ordering::Relaxed)
    }
}

/// A clock that is wrong for 5 s and then right, inside what is believed, a little past
/// it and far from it: 3 s later the sound is heard at the delay it has with a clock
/// that was right all along.
#[test]
fn after_a_wrong_clock_is_set_the_delay_is_the_usual_one() {
    let mut right = Rig::new();
    right.run(8_000, Some(0));
    let usual = right.end.played_ns().expect("it plays");
    assert!((10 * MS..40 * MS).contains(&usual), "{usual} ns");
    assert_eq!(right.end.taken_anew(), 0);
    for behind in [300, 600, 1_000, -1_000] {
        let mut rig = Rig::new();
        rig.run(5_000, Some(behind * MS));
        rig.run(3_000, Some(0));
        assert!(rig.end.taken_anew() > 0, "{behind} ms");
        let played = rig.end.played_ns().expect("it plays");
        // (Its clock is not yet believed again: the converter that takes it by its
        // arrivals adds a little.)
        assert!(
            (played - usual).abs() < 5 * MS,
            "{behind} ms: {played} ns, usually {usual}"
        );
        let need = rig.end.need().expect("it plays").total_ns();
        assert!((need - usual).abs() < 5 * MS, "{behind} ms: {need} ns");
        let last = &rig.tape[rig.tape.len() - RATE as usize..];
        assert!(last.iter().all(|x| (*x - 0.25).abs() < 0.01), "{behind} ms");
    }
}

/// The group's delay belongs to the time before as well: it is let go of with the rest,
/// and the figures of the old time are not told as the new ones.
#[test]
fn a_source_taken_anew_lets_go_of_its_groups_delay() {
    let mut rig = Rig::new();
    rig.run(2_000, Some(300 * MS));
    rig.end.follow_group(500 * MS);
    rig.run(2_000, Some(300 * MS));
    let played = rig.end.played_ns().expect("it plays");
    assert!((played - 500 * MS).abs() < MS, "{played} ns");
    let before = rig.end.taken_anew();
    while rig.end.taken_anew() == before {
        rig.run(5, Some(0));
        assert!(rig.sent < 1_000, "found");
    }
    if rig.sent % 2 == 1 {
        // (The card has not played since.)
        assert_eq!((rig.end.need(), rig.end.played_ns()), (None, None));
    }
    rig.run(100, Some(0));
    let played = rig.end.played_ns().expect("it plays");
    assert!(played < 40 * MS, "{played} ns");
}

/// A group's delay that fell is moved to slowly, or, where the group begins it anew, at
/// once: with no step or gap in the sound, and nothing forgotten that is known of its source.
#[test]
fn a_groups_delay_begun_anew_is_gone_to_at_once() {
    let mut rig = Rig::new();
    rig.run(2_000, Some(0));
    rig.end.follow_group(1_000 * MS);
    rig.run(2_000, Some(0));
    let played = |rig: &Rig| rig.end.played_ns().expect("it plays");
    assert!((played(&rig) - 1_000 * MS).abs() < MS, "{}", played(&rig));
    let need = rig.end.need().expect("it plays").total_ns();
    rig.end.follow_group(60 * MS);
    rig.run(1_000, Some(0));
    assert!(played(&rig) > 990 * MS, "slowly: {}", played(&rig));
    rig.end.group_anew();
    rig.run(20, Some(0));
    assert!((played(&rig) - 60 * MS).abs() < MS, "{}", played(&rig));
    rig.run(1_000, Some(0));
    assert!((played(&rig) - 60 * MS).abs() < MS, "{}", played(&rig));
    assert_eq!((rig.end.taken_anew(), rig.missing()), (0, 0));
    let now = rig.end.need().expect("it plays").total_ns();
    assert!((now - need).abs() < MS, "needs {now} ns, before {need}");
    let heard = &rig.tape[rig.tape.len() - 2 * RATE as usize..];
    assert!(heard.iter().all(|x| (*x - 0.25).abs() < 0.01));
}

/// A card that comes to hold its sound longer is waited for less: the group's delay stays the
/// whole of it, at every block, and is never raised by the change.
#[test]
fn a_card_that_holds_its_sound_longer_does_not_raise_its_groups_delay() {
    let mut rig = Rig::new();
    rig.end.follow_group(100 * MS);
    rig.run(3_000, Some(0));
    rig.latency += 21 * MS;
    rig.run(3_000, Some(0));
    let most = rig.end.shared.top_ns.load(Ordering::Relaxed);
    assert!((most - 100 * MS).abs() < 1_000, "{most} ns");
    // (Its need tells of the change, for the group to go by.)
    let need = rig.end.need().expect("it plays").total_ns();
    assert!((40 * MS..60 * MS).contains(&need), "needs {need} ns");
    rig.end.group_anew();
    rig.run(20, Some(0));
    let played = rig.end.played_ns().expect("it plays");
    assert!((played - 100 * MS).abs() < 3 * MS, "{played} ns");
}

/// A card that seems to hold its sound 12 ms longer than it does, as after this machine's clock
/// was set back, until its clock is fitted again: then the sound is at its usual delay at once,
/// and whoever holds a delay for it and its pictures is told to let go of it.
#[test]
fn what_a_card_was_wrongly_said_to_take_is_not_held() {
    let mut rig = Rig::new();
    rig.run(4_000, Some(0));
    let usual = rig.end.played_ns().expect("it plays");
    rig.latency += 12 * MS;
    rig.run(4_000, Some(0));
    let longer = rig.end.played_ns().expect("it plays");
    assert!((longer - usual - 12 * MS).abs() < 3 * MS, "{longer} ns");
    assert_eq!(rig.end.waits_anew(), 0, "it does take that long");
    rig.latency -= 12 * MS;
    rig.run(3_000, Some(0));
    let played = rig.end.played_ns().expect("it plays");
    assert!((played - usual).abs() < MS, "{played} ns, usually {usual}");
    assert_eq!((rig.end.waits_anew(), rig.end.taken_anew()), (1, 0));
    let need = rig.end.need().expect("it plays").total_ns();
    assert!((need - usual).abs() < MS, "needs {need} ns, plays {usual}");
}

/// On top of a long way comes a share of it, and the fixed room alone where that is asked
/// for or the wait is set by hand.
#[test]
fn the_room_on_top_is_a_share_of_a_long_delay() {
    for (safety, wait, want) in [
        (Safety::default(), NetWait::Auto, 1_750_000),
        (Safety::default().alone(), NetWait::Auto, 300_000),
        (Safety::default(), NetWait::Fixed(35 * MS), 300_000),
    ] {
        let mut rig = Rig::new();
        rig.end.set_safety(safety);
        rig.end.set_wait(wait);
        // (2 ms on its way and numbers 33 ms old: 35 ms. Its block of 5 ms is not counted.)
        rig.run(4_000, Some(33 * MS));
        let needs = rig.end.shared.needs.now();
        assert_eq!(needs.part(Part::Network), 35 * MS, "{wait:?}");
        assert_eq!(needs.part(Part::Safety), want, "{wait:?}");
    }
}

/// The share as the variable says it; what is none leaves the usual one.
#[test]
fn the_share_on_top_is_read_as_a_percentage() {
    for (says, pct) in [
        (None, 5),
        (Some("0"), 0),
        (Some(" 12 "), 12),
        (Some("50"), 50),
        (Some("51"), 5),
        (Some("-1"), 5),
        (Some("much"), 5),
    ] {
        assert_eq!(safety_from(says), Safety::of_pct(pct), "{says:?}");
    }
}

/// The wait for the network changed while it plays: longer or shorter, it is there at once. A
/// shorter one again right after that is moved to slowly, until 3 s after the last time. The
/// sound goes on through all of it, and what the network asks for stays known.
#[test]
fn another_wait_for_the_network_while_it_plays() {
    let mut rig = Rig::new();
    rig.run(8_000, Some(0));
    let usual = rig.end.played_ns().expect("it plays");
    let (allowed, asked) = rig.end.network_ns().expect("it came");
    assert_eq!(allowed, asked);
    rig.end.set_wait(NetWait::Fixed(40 * MS));
    rig.run(200, Some(0));
    let longer = rig.end.played_ns().expect("it plays");
    assert!(
        (longer - usual - (40 * MS - asked)).abs() < 3 * MS,
        "{longer} ns"
    );
    assert_eq!(rig.end.network_ns(), Some((40 * MS, asked)));
    let mut then = |wait: i64, ms: i64| {
        rig.end.set_wait(NetWait::Fixed(wait * MS));
        rig.run(ms, Some(0));
        longer - rig.end.played_ns().expect("it plays")
    };
    let less = then(10, 200);
    assert!((less - 30 * MS).abs() < MS, "{less} ns shorter");
    let less = then(40, 200);
    assert!(less.abs() < MS, "{less} ns shorter");
    let less = then(10, 2_000);
    assert!((MS..4 * MS).contains(&less), "too soon: {less} ns shorter");
    let less = then(10, 1_000);
    assert!((less - 30 * MS).abs() < MS, "{less} ns shorter");
    assert_eq!((rig.end.taken_anew(), rig.missing()), (0, 0));
    let heard = &rig.tape[rig.tape.len() - 10 * RATE as usize..];
    assert!(heard.iter().all(|x| (*x - 0.25).abs() < 0.01));
}

/// The network holds 25 ms of a source's first second, and nothing after that: as soon as that
/// is known to have been the only time, the sound is at once at the delay of one that was never
/// held, and goes on. In a group it waits until the group says so.
#[test]
fn what_was_late_at_the_start_only_is_let_go_of_at_once() {
    let mut never = Rig::new();
    never.run(4_000, Some(0));
    let usual = never.end.played_ns().expect("it plays");
    for grouped in [false, true] {
        let mut rig = Rig::new();
        if grouped {
            rig.end.follow_group(0);
        }
        rig.run(300, Some(0));
        rig.hold_up(5);
        rig.run(700, Some(0));
        let (late, missing) = (rig.end.played_ns().expect("it plays"), rig.missing());
        assert!(late - usual > 15 * MS, "{late} ns, usually {usual}");
        rig.run(2_000, Some(0));
        assert_eq!((rig.end.waits_anew(), rig.end.taken_anew()), (1, 0));
        let played = rig.end.played_ns().expect("it plays");
        if grouped {
            assert!(late - played < 3 * MS, "{played} ns, before {late}");
            rig.end.group_anew();
            rig.run(20, Some(0));
        }
        let played = rig.end.played_ns().expect("it plays");
        assert!((played - usual).abs() < MS, "{played} ns, usually {usual}");
        assert_eq!(rig.missing(), missing);
        let heard = &rig.tape[rig.tape.len() - 2 * RATE as usize..];
        assert!(heard.iter().all(|x| (*x - 0.25).abs() < 0.01));
    }
}

/// A program that starts on a busy machine takes its sound up to 80 ms late, for twenty
/// seconds. Some seconds after that the sound is at its usual delay, and nothing of it was
/// taken for the network's.
#[test]
fn what_a_starting_program_is_late_by_is_let_go_of() {
    let mut never = Rig::new();
    never.run(8_000, Some(0));
    let usual = never.end.played_ns().expect("it plays");
    let mut rig = Rig::new();
    rig.end = rig.end.just_started();
    for _ in 0..40 {
        rig.lay_up(16);
        rig.run(400, Some(0));
    }
    let late = rig.end.played_ns().expect("it plays");
    assert!(late - usual > 50 * MS, "{late} ns, usually {usual}");
    rig.run(12_000, Some(0));
    let played = rig.end.played_ns().expect("it plays");
    assert!(
        (played - usual).abs() < 2 * MS,
        "{played} ns, usually {usual}"
    );
    let (waited, learned) = rig.end.network_ns().expect("a block has come");
    assert!(waited.max(learned) < 5 * MS, "{waited} ns, {learned} ns");
}

/// The place played lies before the source's first sample for a while: that silence is
/// not missing sound. Nor is a pause of the source, but what stays away for less long is.
#[test]
fn silence_before_the_first_sample_is_not_missing() {
    let mut rig = Rig::new();
    rig.end.follow_group(500 * MS);
    rig.run(3_000, Some(0));
    assert_eq!(rig.missing(), 0);
    assert_eq!(rig.tape[RATE as usize / 5], 0.0, "it waits for its group");
    assert!((rig.tape[rig.tape.len() - 1] - 0.25).abs() < 0.01);
    // Nothing for 1 s, and all is heard again.
    rig.run(1_000, None);
    rig.run(1_000, Some(0));
    assert_eq!(rig.missing(), 0);
    // Nothing for 0.3 s.
    rig.run(300, None);
    rig.run(1_000, Some(0));
    let missing = rig.missing() as i64;
    assert!((missing - 14_400).abs() < 500, "{missing}");
    assert!((rig.tape[rig.tape.len() - 1] - 0.25).abs() < 0.01);
}

/// The network brings nothing for 0.6 s and then all of it: longer than a pause, but the
/// source's numbers go on without a jump. What was due meanwhile is missing each time, and
/// counted as a dead moment; the delay stays what it was. Only where that is turned off is it
/// waited for so long the second time. The source itself is taken on as it was.
#[test]
fn a_network_that_is_dead_for_long_is_not_a_pause() {
    for dead_ns in [LearnSettings::default().dead_ns, 0] {
        let mut rig = Rig::dead_after(dead_ns);
        rig.run(4_000, Some(0));
        let usual = rig.end.played_ns().expect("it plays");
        rig.hold_up(120);
        rig.run(4_000, Some(0));
        let missing = rig.missing();
        // (Without what was still to be played as the network stopped.)
        assert!((26_000..=28_800).contains(&missing), "{missing}");
        rig.hold_up(120);
        rig.run(1_000, Some(0));
        let (_, asked) = rig.end.network_ns().expect("it came");
        let played = rig.end.played_ns().expect("it plays");
        let dead = rig.end.dead_moments();
        if dead_ns > 0 {
            assert!(asked < 5 * MS, "{asked} ns");
            let off = played - usual;
            assert!(off.abs() < 3 * MS, "{played} ns, usually {usual}");
            assert_eq!(dead.count, 2);
            assert!((595.0..=610.0).contains(&dead.longest_ms()), "{dead:?}");
        } else {
            assert!((550 * MS..650 * MS).contains(&asked), "{asked} ns");
            assert!(played > 550 * MS, "{played} ns");
            assert_eq!(dead.count, 0);
        }
        let missing = rig.missing() - missing;
        assert!((26_000..=28_800).contains(&missing), "{missing} more");
        assert_eq!(rig.end.taken_anew(), 0);
    }
    // It is quiet for as long, and sends on by the time.
    let mut rig = Rig::new();
    rig.run(4_000, Some(0));
    let usual = rig.end.played_ns().expect("it plays");
    for _ in 0..2 {
        rig.run(600, None);
        rig.run(4_000, Some(0));
    }
    assert_eq!((rig.missing(), rig.end.taken_anew()), (0, 0));
    assert_eq!(rig.end.dead_moments().count, 0);
    let played = rig.end.played_ns().expect("it plays");
    assert!((played - usual).abs() < MS, "{played} ns, usually {usual}");
}

/// Two hold-ups of 150 ms are no dead moments: they are waited for from the second on. Nor is
/// all lateness after a dead moment part of it: where the network takes 30 ms longer from then
/// on, that is waited for, and nothing more is missing.
#[test]
fn short_hold_ups_and_a_slower_network_are_learned() {
    let mut rig = Rig::new();
    rig.run(4_000, Some(0));
    for _ in 0..2 {
        rig.hold_up(30);
        rig.run(4_000, Some(0));
    }
    let (_, asked) = rig.end.network_ns().expect("it came");
    assert!((140 * MS..155 * MS).contains(&asked), "{asked} ns");
    assert_eq!(rig.end.dead_moments().count, 0);

    let mut rig = Rig::new();
    rig.run(4_000, Some(0));
    rig.hold_up(120);
    // (Its numbers go on without a jump.)
    rig.run(30, None);
    rig.run(16_000, Some(30 * MS));
    let (_, asked) = rig.end.network_ns().expect("it came");
    assert!((31 * MS..35 * MS).contains(&asked), "{asked} ns");
    assert_eq!(rig.end.dead_moments().count, 1);
    let missing = rig.missing();
    rig.run(4_000, Some(30 * MS));
    assert_eq!((rig.missing(), rig.end.taken_anew()), (missing, 0));
}

/// A source whose delay is far above the one wanted pauses for 2 s and begins again by the
/// same clock: at the delay wanted, from its first sound on, and nothing was missing.
#[test]
fn a_source_that_pauses_begins_again_at_the_delay_wanted() {
    let mut rig = Rig::new();
    rig.end.follow_group(83 * MS);
    rig.run(3_000, Some(0));
    rig.end.follow_group(50 * MS);
    rig.run(1_000, Some(0));
    let played = rig.end.played_ns().expect("it plays");
    assert!(played > 80 * MS, "it falls slowly: {played} ns");
    rig.run(2_000, None);
    rig.run(200, Some(0));
    let played = rig.end.played_ns().expect("it plays");
    assert!((played - 50 * MS).abs() < MS, "{played} ns");
    assert_eq!(rig.missing(), 0);
    assert_eq!(rig.end.taken_anew(), 0);
    assert!((rig.tape[rig.tape.len() - 1] - 0.25).abs() < 0.01);
}

/// What is heard on three outputs in 6 s of a source from `clock`, a tone of its own in each
/// channel: `counts[0]` channels at first, `counts[1]` from 2 s on and `counts[2]` from 4 s
/// on. And how often it was taken anew, the delay played and what was missing.
fn with_channels(clock: Clock, counts: [usize; 3]) -> ([Vec<f32>; 3], u64, i64, u64) {
    let (mut end, mut out) = ends(RATE, 3);
    let mut tapes = [Vec::new(), Vec::new(), Vec::new()];
    for sent in 0..1_200i64 {
        let from = sent * BLOCK as i64;
        let tone = |c: usize, i: usize| {
            let turns = (440 + 110 * c) as f64 * (from + i as i64) as f64 / f64::from(RATE);
            (0.5 * (std::f64::consts::TAU * turns).sin()) as f32
        };
        let count = match sent {
            0..401 => counts[0],
            401..801 => counts[1],
            _ => counts[2],
        };
        let rows: Vec<Vec<f32>> = (0..count)
            .map(|c| (0..BLOCK).map(|i| tone(c, i)).collect())
            .collect();
        let full = START + Ns::from(sent + 1) * BLOCK_NS;
        let first = (START / 1_000_000_000) as i64 * i64::from(RATE) + from;
        let account = Account::taken(first, RATE, clock).after(BLOCK_NS as u32);
        end.arrived_at(&account, &rows, full + Ns::from(2 * MS), SITE);
        if sent == 200 {
            end.follow_group(60 * MS);
        }
        if sent % 2 == 1 {
            let mut mix = vec![0.0f32; 3 * CARD];
            out.add_at(&mut mix, 3, 5 * MS, full + Ns::from(3 * MS), SITE);
            for frame in mix.as_chunks::<3>().0 {
                for (tape, x) in tapes.iter_mut().zip(frame) {
                    tape.push(*x);
                }
            }
        }
    }
    let missing = end.shared.missing.load(Ordering::Relaxed);
    let played = end.played_ns().expect("it plays");
    (tapes, end.taken_anew(), played, missing)
}

/// A source whose channels become more and fewer again is the same source: the ones that
/// stay are heard as if nothing had happened, to the bit, at the delay of their group, and
/// one that comes or goes does so without a step.
#[test]
fn channels_that_come_and_go_are_not_heard_in_those_that_stay() {
    for clock in [SITE, Clock::Site(9)] {
        for (few, more) in [(2, 3), (1, 2)] {
            let what = format!("{clock:?}, {few} and {more} channels");
            let (always, never, usual, lost) = with_channels(clock, [few; 3]);
            let (heard, anew, played, missing) = with_channels(clock, [few, more, few]);
            for (c, (is, was)) in heard.iter().zip(&always).enumerate().take(few) {
                let other = is.iter().zip(was).position(|(a, b)| a != b);
                assert_eq!(other, None, "{what}: output {c}");
            }
            assert_eq!((anew, played, missing), (never, usual, lost), "{what}");
            assert!((played - 60 * MS).abs() < MS, "{what}: {played} ns");
            // (Its first second is the group's doing.)
            let tape = &heard[more - 1][3 * RATE as usize / 2..];
            let step = tape.windows(2).map(|w| (w[1] - w[0]).abs());
            let step = step.fold(0.0, f32::max);
            assert!(step < 0.07, "{what}: a step of {step}");
            let at = 3 * RATE as usize;
            let loudest = heard[more - 1][at..at + 480].iter().copied();
            assert!(loudest.fold(0.0, f32::max) > 0.45, "{what}: it is heard");
            // What it is without the channel: silent, or the lone one's sound again.
            let end = heard[more - 1].len() - 4_800;
            assert_eq!(heard[more - 1][end..], always[more - 1][end..], "{what}");
        }
    }
}

/// What `mono`, a time of this machine's own clock, is on the site's.
fn on_the_site(mono: Ns) -> Ns {
    mono + 1_797_846_272_441_330_000
}

/// Five seconds of a source without numbers on a card, on a machine that was started days
/// ago. `heard(ms)`: whether the site's clock is read at that time, by the blocks that
/// arrive and by the card. At each block the figures are what they are in any session. Gives
/// what was played, how often the source was taken anew and the samples that were missing.
fn by_two_clocks(heard: impl Fn(i64) -> (bool, bool)) -> (Vec<f32>, u64, u64) {
    let (mut end, mut out) = ends(RATE, 1);
    let (mut counted, mut unheard) = (Counted::default(), Unheard::default());
    let mut tape = Vec::new();
    let own = Clock::Own(3);
    let read = |ms: i64, site: bool| {
        let mono = Ns::from(399_000_000 + ms) * Ns::from(MS);
        if site {
            (on_the_site(mono), SITE)
        } else {
            (mono, own)
        }
    };
    for ms in (0..5_000).step_by(5) {
        let (now, clock) = read(ms, heard(ms).0);
        let account = counted.account(None, RATE, BLOCK, now);
        end.arrived_at(&account, &[vec![0.25f32; BLOCK]], now, clock);
        let missing = end.missing_samples();
        assert!(!unheard.note(missing, RATE, now), "{ms} ms: it is heard");
        let (waited, learned) = end.network_ns().expect("a block has come");
        assert!(waited.max(learned) <= 15 * MS, "{ms} ms: {learned} ns");
        if ms % 10 == 0 {
            let mut mix = vec![0.0f32; CARD];
            let (now, clock) = read(ms + 3, heard(ms).1);
            out.add_at(&mut mix, 1, 5 * MS, now, clock);
            tape.extend(mix);
        }
        let played = end.played_ns().unwrap_or(0);
        assert!(played <= 100 * MS, "{ms} ms: played {played} ns late");
    }
    (tape, end.taken_anew(), end.missing_samples())
}

/// Whether `tape` is the source's sound without a break from `ms` on.
fn whole_from(tape: &[f32], ms: usize) -> bool {
    let from = ms * RATE as usize / 1_000;
    tape[from..].iter().all(|x| (*x - 0.25).abs() < 0.02)
}

/// One block whose time is years off, at the start of a session and in the middle: the
/// source stays as it is taken, and its sound goes on across the one block that is lost.
#[test]
fn one_block_at_a_time_years_off_is_not_waited_for() {
    for odd in [10, 100, 2_500] {
        let (tape, anew, missing) = by_two_clocks(|ms| (ms == odd, false));
        assert_eq!(anew, 0, "{odd} ms");
        assert!(missing <= 960, "{odd} ms: {missing} samples missing");
        assert!(whole_from(&tape, odd as usize + 500), "{odd} ms");
    }
}

/// The first call at which the card has a source without numbers to play, in milliseconds: its
/// first 20 blocks only tell the time.
const FIRST_CALL: i64 = 100;

/// The card reads the site's clock at one call, or at one now and then, and its own at all
/// others: it plays on to the sample, and does not begin anew. From its second call on,
/// while they still only tell the time, and while it plays.
#[test]
fn a_card_that_reads_another_clock_once_plays_on() {
    let plain = by_two_clocks(|_| (false, false));
    assert!(whole_from(&plain.0, 500));
    for odd in [FIRST_CALL + 10, 200, 2_500] {
        assert!(by_two_clocks(|ms| (false, ms == odd)) == plain, "{odd} ms");
    }
    let often = by_two_clocks(|ms| (false, ms % 500 == 250));
    assert!(often == plain, "now and then");
}

/// The one odd reading is the card's very first: there is none before it that it could be told
/// by. The card finds out at its third call and begins anew then, so the sound begins those two
/// calls later, and is as ever from there on.
#[test]
fn a_card_whose_first_reading_is_another_clocks_begins_two_calls_later() {
    let silent = |tape: &[f32]| tape.iter().take_while(|x| x.abs() < 0.01).count();
    let (plain, _, missing) = by_two_clocks(|_| (false, false));
    let odd = by_two_clocks(|ms| (false, ms == FIRST_CALL));
    let later = silent(&odd.0) as i64 - silent(&plain) as i64;
    assert!(
        (later - 2 * CARD as i64).abs() < 48,
        "{later} samples later"
    );
    assert!(whole_from(&odd.0, 500));
    assert_eq!((odd.1, odd.2), (0, missing));
}

/// The site's clock is heard for the first time some moments into a session, or is lost in
/// it, by the card a little before the blocks or a little after: the source is heard again
/// within half a second, at its usual delay.
#[test]
fn a_session_is_heard_on_by_another_clock() {
    for turn in [50, 1_000, 3_000] {
        for (to_site, card) in [(true, 0), (true, 10), (false, 0), (false, -10)] {
            let site = |ms: i64, from: i64| (ms >= from) == to_site;
            let (tape, anew, missing) = by_two_clocks(|ms| (site(ms, turn), site(ms, turn + card)));
            let what = format!("{turn} ms, to the site's: {to_site}, the card {card} ms later");
            assert_eq!(anew, 1, "{what}");
            assert!(missing <= u64::from(RATE) / 2, "{what}: {missing} missing");
            assert!(whole_from(&tape, turn as usize + 500), "{what}");
        }
    }
}

/// Who stands still in [`stands_still`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stands {
    /// The whole program: the card's thread, and the one its sound comes in by.
    Program,
    /// The network alone. The card goes on.
    Network,
}

/// What came of it.
struct After {
    /// The delay wanted before the first time, after it, after the second and at the end.
    wanted: [i64; 4],
    missing: u64,
    silent_ms: f64,
    line: String,
}

/// A source plays on a card, and `who` stands still three times for `stood` ms. What the source
/// owes by then comes at once when it goes on, and a card whose buffer ran empty tells of a
/// fault. The delay played is the one wanted a fifth of a second later, each time. `numbered`:
/// the source gives its sound numbers; else it is counted as it comes.
fn stands_still(who: Stands, stood: i64, numbered: bool) -> After {
    const CALL: usize = 240;
    let stands = [6_000, 10_000, 14_000];
    let (mut end, mut out) = ends(RATE, 2);
    end.follow_group(30 * MS);
    let mut counted = Counted::default();
    let zero = (START / 1_000_000_000) as i64 * i64::from(RATE);
    let mut wanted = [0; 4];
    // Up to when the source has sent its sound, and when the card's next block is heard, ms.
    let (mut sent, mut heard) = (0i64, 10i64);
    for t in 0..34_000i64 {
        let still = stands.iter().any(|s| (*s..*s + stood).contains(&t));
        if still && who == Stands::Program {
            continue;
        }
        let now = START + Ns::from(t * MS);
        let ran_empty = who == Stands::Program && stands.iter().any(|s| *s + stood == t);
        // (A buffer of two blocks. Begun again, a card may say that it holds less than it
        // does. After a long time its end begins anew, and its first second is let go of.)
        let says: &[i64] = if ran_empty {
            out.card_fault();
            heard = t + 5;
            if stood < 100 { &[0, 5] } else { &[5, 10] }
        } else if heard - 10 == t {
            &[10]
        } else {
            &[]
        };
        for held in says {
            let mut mix = vec![0.0f32; 2 * CALL];
            out.add_at(&mut mix, 2, held * MS, now, SITE);
            heard += 5;
        }
        while sent <= t && !still {
            let first = zero + sent * i64::from(RATE / 1_000);
            let account = match numbered {
                true => Account::taken(first, RATE, SITE),
                false => counted.account(None, RATE, 480, now),
            };
            end.arrived_at(&account, &[[0.25f32; 480]; 2], now, SITE);
            sent += 10;
        }
        let since = stands.iter().map(|s| t - s - stood).filter(|s| *s >= 0);
        let settled = since.min().is_none_or(|since| since >= 200);
        if t > 3_000 && settled && !still {
            let played = end.played_ns().expect("it plays");
            let stated = end.shared.stated_ns.load(Ordering::Relaxed);
            assert!(
                (played - stated).abs() < 2 * MS,
                "{who:?}, {stood} ms, at {t} ms: {played} ns, wanted {stated}"
            );
            wanted[stands.iter().filter(|s| **s < t).count()] = stated;
        }
    }
    assert_eq!(end.taken_anew(), 0);
    After {
        wanted,
        missing: end.missing_samples(),
        silent_ms: end.plays().expect("it plays").silent_ms,
        line: end.shared.line().expect("it plays"),
    }
}

/// However long a program stands still, a little longer than the card's buffer lasts or so long
/// that the card's end begins anew: that is not added to the delay played, what lay here
/// meanwhile is not taken for late on its way, and the status tells of the fault.
#[test]
fn a_program_that_stands_still_does_not_add_to_the_delay() {
    for stood in [20, 60, 200] {
        let after = stands_still(Stands::Program, stood, true);
        for wanted in after.wanted {
            assert!((wanted - 30 * MS).abs() < MS, "{stood} ms: {wanted} ns");
        }
        assert!(after.line.contains("card faults 3"), "{}", after.line);
        // (The card asked before the source went on.)
        assert!(after.missing > 0 || stood != 60, "it is counted");
        // (Three times what it stood still for beyond what the card held, and 50 ms.)
        let silent = if stood == 200 { 600.0..800.0 } else { 0.0..0.1 };
        assert!(silent.contains(&after.silent_ms), "{} ms", after.silent_ms);
    }
}

/// A program that writes blocks of 10 ms and plays them is stopped for 20 ms, 4 s and 8 s
/// after its start, writer and card's thread together: with a card that holds enough for that,
/// and with one that runs empty and doesn't tell. Whichever of the two goes on first, however
/// the source is numbered: no more than the length of the stop is missing.
#[test]
fn a_short_stop_of_writer_and_player_misses_no_more_than_its_length() {
    const LEN: usize = 480;
    let zero = (START / 1_000_000_000) as i64 * i64::from(RATE);
    for (holds, card_first, clock, phase) in [5, 30].into_iter().flat_map(|holds| {
        [false, true].into_iter().flat_map(move |first| {
            [SITE, Clock::Unlocked]
                .into_iter()
                .flat_map(move |clock| [0, 5].map(|phase| (holds, first, clock, phase)))
        })
    }) {
        let what = format!("holds {holds} ms, card first: {card_first}, {clock:?}, {phase} ms");
        let (mut end, mut out) = ends(RATE, 2);
        let stops = [4_000 + phase, 8_000 + phase];
        // (The blocks written, and when the card's next one is heard, in ms.)
        let (mut written, mut heard) = (0i64, holds + 3);
        let mut before = 0;
        for t in 0..11_000i64 {
            if stops.contains(&t) {
                before = end.missing_samples();
            }
            if stops.iter().any(|s| (*s..*s + 20).contains(&t)) {
                continue;
            }
            let now = START + Ns::from(t * MS);
            for card in [card_first, !card_first] {
                while !card && (written + 1) * 10 <= t {
                    let first = zero + written * LEN as i64;
                    let account = Account::taken(first, RATE, clock).after(10 * MS as u32);
                    end.arrived_at(&account, &[[0.25f32; LEN]; 2], now, SITE);
                    written += 1;
                }
                while card && heard - holds <= t {
                    // (What was due before has run dry.)
                    heard = heard.max(t);
                    let mut mix = vec![0.0f32; 2 * LEN];
                    out.add_at(&mut mix, 2, (heard - t) * MS, now, SITE);
                    heard += 10;
                }
            }
            let more = end.missing_samples() - before;
            assert!(
                t < stops[0] || more <= 960,
                "{what}, at {t} ms: {more} missing"
            );
        }
    }
}

/// The network brings nothing for 60 ms and then all of it, and the card goes on meanwhile:
/// that is learned as ever, from the second time on.
#[test]
fn a_network_that_stands_still_is_learned_the_second_time() {
    let after = stands_still(Stands::Network, 60, true);
    for wanted in &after.wanted[..2] {
        assert!((wanted - 30 * MS).abs() < MS, "{:?}", after.wanted);
    }
    for wanted in &after.wanted[2..] {
        assert!((70 * MS..85 * MS).contains(wanted), "{:?}", after.wanted);
    }
    assert!(after.line.contains("card faults 0"), "{}", after.line);
}

/// The same of a source that gives no numbers, which is learned from the first time on: only
/// what the network did.
#[test]
fn a_source_without_numbers_learns_the_networks_lateness_alone() {
    let after = stands_still(Stands::Program, 40, false);
    for wanted in after.wanted {
        let more = wanted - after.wanted[0];
        assert!(more.abs() < 2 * MS, "{:?}", after.wanted);
    }
    let after = stands_still(Stands::Network, 40, false);
    let more = after.wanted[1] - after.wanted[0];
    assert!(more > 15 * MS, "{:?}", after.wanted);
}
