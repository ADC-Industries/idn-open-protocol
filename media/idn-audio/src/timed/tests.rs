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
        let (end, out) = ends(RATE, 1);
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

/// The wait for the network changed while it plays: longer, it is there at once; shorter, it
/// begins to fall at once, not only when the time a delay is held for is over. The sound
/// goes on through both, and what the network asks for stays known.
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
    rig.end.set_wait(NetWait::Fixed(10 * MS));
    rig.run(6_000, Some(0));
    let falling = rig.end.played_ns().expect("it plays");
    assert!(
        (2 * MS..9 * MS).contains(&(longer - falling)),
        "{falling} ns"
    );
    assert_eq!((rig.end.taken_anew(), rig.missing()), (0, 0));
    let heard = &rig.tape[rig.tape.len() - 13 * RATE as usize..];
    assert!(heard.iter().all(|x| (*x - 0.25).abs() < 0.01));
}

/// The place played lies before the source's first sample for a while: that silence is
/// not missing sound. What stays away later is.
#[test]
fn silence_before_the_first_sample_is_not_missing() {
    let mut rig = Rig::new();
    rig.end.follow_group(500 * MS);
    rig.run(3_000, Some(0));
    assert_eq!(rig.missing(), 0);
    assert_eq!(rig.tape[RATE as usize / 5], 0.0, "it waits for its group");
    assert!((rig.tape[rig.tape.len() - 1] - 0.25).abs() < 0.01);
    // Nothing for 1 s: the last 0.5 s of it are due by now.
    rig.run(1_000, None);
    let missing = rig.missing() as i64;
    assert!((missing - 24_000).abs() < 1_500, "{missing}");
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
