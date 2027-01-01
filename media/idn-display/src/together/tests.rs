//! Picture and sound of one source in pretend time: a flash and a click stamped alike, a
//! path with jitter, a card and a screen, each on its own beat. Nothing sleeps, and there
//! is no window and no card.

use super::*;
use crate::timing::{Queue, shifted};
use idn_audio::timed;
use idn_sound::convert::Converter;
use idn_sound::counted::Counted;
use idn_sound::delay::{LearnSettings, NetWait};
use idn_sound::moment::Moments;
use idn_sound::time::{Account, Clock, Ns, length_ns, start_of};
use idn_sound::together::{Apart, SoundEnd};
use std::collections::BTreeMap;
use std::time::Instant;

const SECOND: Ns = 1_000_000_000;
const MS: i64 = 1_000_000;
const RATE: u32 = 48_000;
/// Samples in a block of sound and of the card: 5 ms.
const BLOCK: usize = 240;
const BLOCK_NS: Ns = 5_000_000;
/// The run begins here on the site's timeline.
const START: Ns = 1_000 * SECOND;
const SITE: Clock = Clock::Site(0x51DE);
/// This machine's own clock, and how far it is behind the site's.
const OWN: Clock = Clock::Own(3);
const BEHIND: Ns = 900 * SECOND;
const REFRESH: i64 = 16_666_667;
/// A screen draws this long before a refresh.
const DRAW: Ns = 4_000_000;
/// How early pictures are queued for a screen whose refreshes are read.
const LEAD: i64 = REFRESH + 5 * MS;
/// One refresh and one sample: how far flash and click may be apart.
const APART: Ns = REFRESH as Ns + 20_834;

/// A wall knows a clock that was set after so many answers from its source.
const MEASURED_AFTER: Ns = 2 * SECOND;

/// How a run is set up. Times in nanoseconds, moments counted from the start.
#[derive(Clone, Copy)]
struct Run {
    seconds: i64,
    pictures: bool,
    sound: bool,
    /// The sound's way here is this much longer than the pictures'.
    sound_later: i64,
    /// Seconds in which everything comes 20 ms later.
    late: &'static [i64],
    /// The source sends no sound between these two moments, in milliseconds from the start.
    quiet: Option<(i64, i64)>,
    /// The source is on a clock of its own.
    foreign: bool,
    /// Part of a wall of screens that shows its pictures at `wall_ns` unless it waits for the
    /// sound (`Some(true)`).
    wall: Option<bool>,
    wall_ns: i64,
    /// The wall's delay from a moment on, in milliseconds from the start, in place of that.
    walls: &'static [(i64, i64)],
    /// The wall takes the source's clock by its own measurement, which follows a change
    /// [`MEASURED_AFTER`] later.
    measures: bool,
    /// The source's clock, which it says is the site's, is this much ahead until this
    /// second: its samples' numbers and its stamps.
    wrong: Option<(i64, i64)>,
    /// The source's clock is set by so much at this moment, in milliseconds from the start,
    /// and stays so.
    set: Option<(i64, i64)>,
    /// The card is open from this moment on, in milliseconds from the start: sound that comes
    /// before goes nowhere.
    opens: i64,
    /// How long the network is waited for, from which second on.
    waits: &'static [(i64, NetWait)],
    /// The sound comes without numbers, stamped up to 4 ms late: as it was sent.
    unnumbered: bool,
    /// From this second on the card holds what it is given for so much longer, and says so.
    holds: Option<(i64, i64)>,
    /// Which start of the feed it is: when in the source's sound it is taken up, how late
    /// its first blocks come, when the card calls, and all the jitter. 0: from the source's
    /// first sample on, none of it late.
    start: u64,
    /// The site's clock is known here from this moment on, in milliseconds from the start:
    /// until then the time is read from this machine's own.
    told: i64,
}

impl Run {
    /// The time as it is read at the moment `at`, and the clock it is of.
    fn read(&self, at: Ns) -> (Ns, Clock) {
        if at < START + Ns::from(self.told * MS) {
            (at - BEHIND, OWN)
        } else {
            (at, SITE)
        }
    }

    /// How long the card holds what it is given at the moment `at`.
    fn held(&self, at: Ns) -> i64 {
        let more = match self.holds {
            Some((from, ns)) if at >= START + Ns::from(from) * SECOND => ns,
            _ => 0,
        };
        5 * MS + more
    }

    /// The wall's delay at the moment `at`, unless it waits for the sound.
    fn walls_at(&self, at: Ns) -> i64 {
        let since = |ms: i64| at >= START + Ns::from(ms * MS);
        let set = self.walls.iter().rev().find(|(from, _)| since(*from));
        set.map_or(self.wall_ns, |(_, ns)| *ns)
    }

    /// How far the source's clock is ahead at the moment `at`.
    fn ahead(&self, at: Ns) -> i64 {
        match self.wrong {
            Some((ns, until)) if at < START + Ns::from(until) * SECOND => ns,
            _ => match self.set {
                Some((ns, from)) if at >= START + Ns::from(from * MS) => ns,
                _ => 0,
            },
        }
    }

    /// How far the wall takes it to be ahead at the moment `at`.
    fn measured(&self, at: Ns) -> i64 {
        let known = self.measures && at >= START + MEASURED_AFTER;
        if known {
            self.ahead(at - MEASURED_AFTER)
        } else {
            0
        }
    }
}

const PLAIN: Run = Run {
    seconds: 12,
    pictures: true,
    sound: true,
    sound_later: 0,
    late: &[],
    quiet: None,
    foreign: false,
    wall: None,
    wall_ns: 20 * MS,
    walls: &[],
    measures: false,
    wrong: None,
    set: None,
    opens: 0,
    waits: &[],
    unnumbered: false,
    holds: None,
    start: 0,
    told: 0,
};

/// What was seen and heard, by the second the flash and the click are stamped with.
#[derive(Default)]
struct Seen {
    flashes: BTreeMap<i64, Ns>,
    clicks: BTreeMap<i64, (f32, Ns)>,
    /// The moments the flashes were given to the screen for, whatever its refreshes.
    moments: BTreeMap<i64, Ns>,
    /// When each picture was given to the screen for, none before it was given, and how long
    /// after its moment that is.
    given: Vec<(Ns, Ns)>,
    /// How long pictures were to wait, at the end of each second.
    asked: Vec<i64>,
    /// At the end of each second (entry 0: the first): the pictures' delay and the sound's.
    delays: Vec<(i64, Option<i64>)>,
    /// What the wall was last told of the sound, and what the sound needed.
    told: Option<SyncSound>,
    need: Option<Delay>,
    /// Samples of the sound that were missing.
    missing: u64,
}

enum Event {
    /// Block `b` of the sound arrives.
    Sound(i64),
    /// Picture `k`, which came at the time given, is ready to draw.
    Picture(i64, Ns),
    /// The card asks for a block whose first sample is heard at the time given, and says it
    /// holds it for so long.
    Card(Ns, i64),
    /// The screen draws for the refresh at the time given.
    Draw(Ns),
    Look,
}

/// A number from 0 to 1, the same in every run.
fn unit(z: &mut u64) -> f64 {
    *z ^= *z << 13;
    *z ^= *z >> 7;
    *z ^= *z << 17;
    (*z >> 11) as f64 / (1u64 << 53) as f64
}

fn events(run: &Run) -> Vec<(Ns, Event)> {
    let mut z = 0x2545_F491_4F6C_DD1D ^ (run.start << 20);
    // Where in the source the feed is taken up, how long its first sound takes to come, and
    // when in a block the card calls.
    let mut phase = |most: i64| match run.start {
        0 => 0,
        _ => (unit(&mut z) * most as f64) as Ns,
    };
    let joined = START + phase(100 * MS);
    let (first_way, card_phase) = (phase(60 * MS), phase(5 * MS));
    let mut out = Vec::new();
    let end = START + Ns::from(run.seconds) * SECOND;
    let late = |at: Ns| {
        let second = ((at - START) / SECOND) as i64;
        if run.late.contains(&second) {
            20 * MS
        } else {
            0
        }
    };
    let mut jitter = |most: i64| (unit(&mut z) * most as f64) as Ns;
    let blocks = run.seconds * i64::from(RATE) / BLOCK as i64;
    for b in 0..blocks {
        let at = START + Ns::from(b) * BLOCK_NS;
        let ms = b * 5;
        let quiet = run.quiet.is_some_and(|(from, to)| (from..to).contains(&ms));
        if run.sound && at >= joined && !quiet {
            // A block leaves once it is full, and is 1 to 3 ms on its way.
            let way = Ns::from(MS + run.sound_later + late(at)) + jitter(2 * MS);
            let came = (at + BLOCK_NS + way).max(joined + first_way);
            out.push((came, Event::Sound(b)));
        }
        // The card calls late by up to 0.4 ms; what it is given is heard 5 ms after it
        // should have called.
        let call = at + 3_000_000 + card_phase;
        let held = run.held(call);
        let heard = call + Ns::from(held);
        out.push((call + jitter(400_000), Event::Card(heard, held)));
    }
    for k in 0..run.seconds * 60 {
        let at = START + Ns::from(k) * SECOND / 60;
        if run.pictures && at >= joined {
            // 2 to 6 ms on its way, 4 ms to decode.
            let came = at + Ns::from(2 * MS + late(at)) + jitter(4 * MS);
            out.push((came + 4_000_000, Event::Picture(k, came)));
        }
        let refresh = at + 7_100_000;
        out.push((refresh - DRAW, Event::Draw(refresh)));
    }
    let mut at = START;
    while at < end {
        out.push((at, Event::Look));
        at += 250_000;
    }
    out.sort_by_key(|e| e.0);
    out
}

/// Runs it, wired as the receiving thread wires it.
fn go(run: Run) -> Seen {
    let mut seen = Seen::default();
    let mut together: Together<i64> = Together::new(Settings {
        refresh_ns: REFRESH,
        ..Settings::default()
    });
    let mut stamps = Stamps::default();
    let mut time = Moments::default();
    let mut counted = Counted::default();
    let (mut end, mut out) = timed::ends(RATE, 1);
    let mut queue: Queue<i64> = Queue::default();
    let zero = Instant::now() + Duration::from_secs(1);
    let instant = |at: Ns| shifted(zero, at - START);
    // The source's own clocks, where it isn't on the site's: its samples' and its stamps'.
    let (samples_off, stamps_off, clock) = if run.foreign {
        (-7_777, 3 * SECOND, Clock::Own(9))
    } else {
        (0, 0, SITE)
    };
    let hold = Hold {
        on: run.wall == Some(true),
        max: Duration::from_millis(200),
    };
    let mut wall = run.wall_ns;
    let first_sample = (START / SECOND) as i64 * i64::from(RATE);
    let mut second = 0;
    for (now, event) in events(&run) {
        let since = ((now - START) / SECOND) as i64;
        let set = run.waits.iter().rev().find(|(from, _)| since >= *from);
        let wait = set.map_or(NetWait::Auto, |(_, wait)| *wait);
        // The time as it is read, and as the pictures and their delay go by it. (The card's
        // thread reads it for itself.)
        let (read, clock_here) = run.read(now);
        let on = match event {
            Event::Card(..) | Event::Draw(_) => now,
            _ => {
                let moment = time.take(read, clock_here, (now - START) as i64);
                if moment.anew {
                    together.begin_again();
                    stamps = Stamps::default();
                }
                moment.now
            }
        };
        let open = now >= START + Ns::from(run.opens * MS);
        match event {
            Event::Sound(_) | Event::Card(..) if !open => {}
            Event::Sound(b) => {
                let first = first_sample + b * BLOCK as i64;
                let samples: Vec<f32> = (0..BLOCK as i64)
                    .map(|i| {
                        let click = (first + i) % i64::from(RATE) == 0;
                        if click { 0.9 } else { 0.0 }
                    })
                    .collect();
                let ahead = run.ahead(start_of(first, RATE));
                let number = first + samples_off + ahead * i64::from(RATE) / 1_000_000_000;
                let late = if run.unnumbered { b * 1_597 % 4_001 } else { 0 };
                let stamp = start_of(first, RATE) + stamps_off + Ns::from(ahead + late * 1_000);
                let account = if run.unnumbered {
                    counted.account(Some(stamp), RATE, BLOCK, read)
                } else {
                    Account::taken(number, RATE, clock).after(BLOCK_NS as u32)
                };
                end.set_wait(wait);
                end.arrived_at(&account, &[samples], read, clock_here);
                if stamps.sound(Some(stamp), account.taken_at(), end.how_taken()) {
                    together.source_was_set();
                }
                if !run.walls.is_empty() {
                    wall = run.walls_at(now);
                }
                if run.wall.is_some() && run.measures {
                    // The moment the wall gives the block, by the clock as it takes it.
                    let present = stamp - Ns::from(run.measured(now)) + Ns::from(wall);
                    let by_numbers = end.how_taken().is_some_and(|how| how.0);
                    let said = by_numbers.then_some(present - stamp);
                    let taken = stamps.taken(Some(stamp)).unwrap_or(account.taken_at());
                    let at = on + (present - now);
                    if let Some(ns) = wall_delay(said, at, end.here(taken)) {
                        together.wall(ns);
                    }
                } else if run.wall.is_some() {
                    together.wall(wall);
                }
                together.with_sound(&mut end, on);
                if run.wall.is_some()
                    && let Some(need) = end.need()
                {
                    let told = for_the_wall(&need, hold);
                    if told.hold_pictures {
                        // The wall's side: the sound's age as it comes and what it is told.
                        let age = need.part(Part::Source) + need.part(Part::Network);
                        wall = run.wall_ns.max(age + told.card.as_nanos() as i64);
                    }
                    seen.told = Some(told);
                }
                seen.need = end.need();
            }
            Event::Picture(k, came) => {
                let true_stamp = START + Ns::from(k) * SECOND / 60;
                let said = true_stamp + Ns::from(run.ahead(true_stamp));
                let site = (!run.foreign && clock_here == SITE).then_some(said);
                let how = end.how_taken();
                let came = on - (now - came);
                let (at, changed) =
                    stamps.place(Some(said + stamps_off), site, came, how, |t| end.here(t));
                if changed {
                    together.placed_anew(at, came);
                }
                together.picture(at, came, on, k, 1);
            }
            Event::Card(heard, held) => {
                let mut mix = vec![0.0f32; BLOCK];
                out.add_at(&mut mix, 1, held, read, clock_here);
                for (i, x) in mix.iter().enumerate() {
                    let at = heard + start_of(i as i64, RATE);
                    let click = seen
                        .clicks
                        .entry(((at - START) / SECOND) as i64)
                        .or_insert((0.3, 0));
                    if x.abs() > click.0 {
                        *click = (x.abs(), at);
                    }
                }
            }
            Event::Draw(refresh) => {
                let period = Duration::from_nanos(REFRESH as u64);
                if let Some((_, k)) = queue.take(instant(refresh), period)
                    && k % 60 == 0
                {
                    seen.flashes.insert(k / 60, refresh);
                }
            }
            Event::Look => {
                together.set_wait(wait, on);
                together.follow(on);
                while let Some((at, k)) = together.due(on, LEAD) {
                    let at = now + (at - on).clamp(-MOST_AHEAD_NS, MOST_AHEAD_NS);
                    let stamp = START + Ns::from(k) * SECOND / 60;
                    seen.given.push((at.max(now), at.max(now) - stamp));
                    if k % 60 == 0 {
                        seen.moments.insert(k / 60, at);
                    }
                    queue.push(instant(at), k);
                }
                if now >= START + Ns::from(second + 1) * SECOND {
                    second += 1;
                    seen.delays.push((together.pictures_ns(), end.played_ns()));
                    seen.asked
                        .extend(together.waits().map(|waits| waits.asked_ns));
                }
            }
        }
    }
    // (A second without a click.)
    seen.clicks.retain(|_, c| c.1 != 0);
    seen.missing = end.missing_samples();
    seen
}

/// Flash and click of each of `seconds` are at the same moment, within one refresh and one
/// sample, and each as long after its stamp as was said.
fn at_the_same_moment(seen: &Seen, seconds: std::ops::Range<i64>) {
    for s in seconds {
        let stamp = START + Ns::from(s) * SECOND;
        let flash = *seen
            .flashes
            .get(&s)
            .unwrap_or_else(|| panic!("no flash {s}"));
        let click = seen
            .clicks
            .get(&s)
            .unwrap_or_else(|| panic!("no click {s}"))
            .1;
        assert!(
            (flash - click).abs() <= APART,
            "second {s}: flash after {} ns, click after {} ns",
            flash - stamp,
            click - stamp
        );
    }
}

#[test]
fn a_flash_and_a_click_stamped_alike_are_seen_and_heard_together() {
    // The pictures need more, then the sound.
    for (sound_later, about) in [(0, 23), (30 * MS, 50)] {
        let seen = go(Run {
            sound_later,
            ..PLAIN
        });
        at_the_same_moment(&seen, 4..11);
        let (pictures, sound) = *seen.delays.last().expect("a run");
        let sound = sound.expect("sound plays");
        // One delay, and about what the slower of the two needs.
        // (The sound's is read a few blocks apart, and swings by microseconds.)
        assert!(
            (pictures - sound).abs() < MS / 5,
            "{pictures} and {sound} ns"
        );
        assert!(
            (pictures - about * MS).abs() < 4 * MS,
            "{pictures} ns for {about} ms"
        );
        // The click is heard at the delay that is said, to a few samples.
        let click = seen.clicks[&10].1 - (START + 10 * SECOND);
        assert!(
            (click - Ns::from(sound)).abs() < 100_000,
            "heard after {click} ns, said {sound} ns"
        );
    }
}

/// A source on a clock of its own: its pictures are placed beside the sound that is
/// stamped alike.
#[test]
fn a_source_on_another_clock_is_seen_and_heard_together() {
    let seen = go(Run {
        foreign: true,
        ..PLAIN
    });
    at_the_same_moment(&seen, 5..11);
}

/// A source whose site clock is too old for 5 s and then right, by an age a slow way could
/// make, by one a little past what is believed and by one far from it: 3 s later its
/// picture and its sound are together, at the delay they have with a clock that was right.
#[test]
fn after_a_wrong_clock_is_set_both_are_at_their_usual_delay() {
    let usual = go(PLAIN).delays.last().expect("a run").0;
    for wrong in [300 * MS, 600 * MS, SECOND as i64] {
        let seen = go(Run {
            wrong: Some((-wrong, 5)),
            ..PLAIN
        });
        at_the_same_moment(&seen, 8..11);
        for (pictures, sound) in &seen.delays[7..] {
            let sound = sound.expect("sound plays");
            assert!(
                (pictures - usual).abs() < 6 * MS && (sound - usual).abs() < 6 * MS,
                "{wrong} ns: pictures {pictures} ns, sound {sound} ns, usually {usual}"
            );
        }
    }
}

/// Seconds 6 to 10 of a run whose picture and sound both have the delay of a source without
/// numbers whose clock is right, or nearly, and are together.
fn at_the_usual_delay(seen: &Seen, what: &str) {
    let plain = go(Run {
        unnumbered: true,
        ..PLAIN
    });
    let usual = plain.delays.last().expect("a run").0;
    at_the_same_moment(seen, 7..11);
    for second in 6..11 {
        let (pictures, sound) = seen.delays[second];
        let sound = sound.expect("sound plays");
        assert!(
            (pictures - usual).abs() < 10 * MS && (sound - usual).abs() < 10 * MS,
            "{what}, {second}: pictures {pictures} ns, sound {sound} ns, usually {usual}"
        );
        let asked = seen.asked[second];
        assert!(asked < 60 * MS, "{what}, {second}: waits {asked} ns");
    }
}

/// A source whose sound comes without numbers and whose clock is set back by 300 ms in the
/// second its pictures' lateness begins to count. The first picture stamped by the new clock
/// is there before the first such sound: laid beside the sound by the old one it seems 300 ms
/// late. That is no need of the pictures: a few seconds later both are at the usual delay.
#[test]
fn a_clock_set_back_in_the_first_seconds_is_not_waited_for() {
    // (Each time just before a picture, and in the middle of a block of sound.)
    for picture in [67, 76, 85, 94, 103] {
        let seen = go(Run {
            unnumbered: true,
            set: Some((-300 * MS, picture * 1_000 / 60)),
            ..PLAIN
        });
        at_the_usual_delay(&seen, &format!("set at picture {picture}"));
    }
}

/// A source without numbers that says it is on the site's clock and is 300 ms behind it, and
/// a card that is open only after two seconds: until then the pictures are placed by their
/// stamps and are 300 ms late by them. With the first sound they lie beside it, and nothing of
/// that is left.
#[test]
fn pictures_late_by_a_wrong_clock_until_the_card_is_open_leave_no_delay_behind() {
    for opens in [1_500, 2_000, 2_500] {
        let seen = go(Run {
            unnumbered: true,
            wrong: Some((-300 * MS, 60)),
            opens,
            ..PLAIN
        });
        let before = seen.delays[1].0;
        assert!(
            opens < 2_500 || before > 300 * MS,
            "{before} ns: late so far"
        );
        at_the_usual_delay(&seen, &format!("open after {opens} ms"));
    }
}

#[test]
fn both_move_together_after_two_late_seconds_and_not_after_one() {
    let seen = go(Run {
        seconds: 22,
        late: &[7, 13],
        ..PLAIN
    });
    let at = |s: usize| {
        let (pictures, sound) = seen.delays[s];
        (pictures, sound.expect("sound plays"))
    };
    let (before, once, twice) = (at(5), at(11), at(16));
    assert!((once.0 - before.0).abs() < MS / 2, "{before:?} {once:?}");
    assert!((once.1 - before.1).abs() < MS / 2, "{before:?} {once:?}");
    let rose = 18 * MS..22 * MS;
    assert!(rose.contains(&(twice.0 - before.0)), "{before:?} {twice:?}");
    assert!(rose.contains(&(twice.1 - before.1)), "{before:?} {twice:?}");
    assert!((twice.0 - twice.1).abs() < MS / 5, "{twice:?}");
    at_the_same_moment(&seen, 4..7);
    at_the_same_moment(&seen, 9..13);
    at_the_same_moment(&seen, 16..21);
}

/// With a fixed wait for the network neither picture nor sound is held longer for what
/// comes late, however often. (Sound that all comes later than that by its numbers is played by
/// its arrivals from then on. That takes one more converter, and no more.) Another figure set
/// meanwhile moves both, together, and at once though a delay is else held for a while.
#[test]
fn a_fixed_wait_holds_both_and_another_moves_both() {
    let seen = go(Run {
        seconds: 22,
        late: &[3, 5],
        waits: &[(0, NetWait::Fixed(20 * MS)), (8, NetWait::Fixed(5 * MS))],
        ..PLAIN
    });
    let at = |s: usize| {
        let (pictures, sound) = seen.delays[s];
        (pictures, sound.expect("sound plays"))
    };
    let (first, before, after) = (at(2), at(7), at(12));
    let converter = Converter::new(RATE, RATE, Default::default()).expect("a converter");
    let more = -MS / 2..length_ns(converter.look_ahead() as i64, RATE);
    assert!(more.contains(&(before.0 - first.0)), "{first:?} {before:?}");
    assert!(more.contains(&(before.1 - first.1)), "{first:?} {before:?}");
    // (On its way down: a millisecond in a second, or sooner in a quiet moment.)
    assert!(
        (2 * MS..16 * MS).contains(&(before.0 - after.0)),
        "{before:?} {after:?}"
    );
    assert!((after.0 - after.1).abs() < MS / 5, "{after:?}");
    at_the_same_moment(&seen, 9..21);
}

/// A feed that is there before this machine knows the site's clock: its time is that of
/// another clock from the third second on. The pictures go on through that, none waits for
/// what the old clock made of the sound's delay or of their own, and a few seconds later
/// they are with their sound as ever: for sound without numbers, numbered by the site's
/// clock, and by a clock of its own.
#[test]
fn a_feed_goes_on_when_the_sites_clock_is_told() {
    for (unnumbered, foreign) in [(true, false), (false, false), (false, true)] {
        let seen = go(Run {
            seconds: 15,
            told: 3_000,
            unnumbered,
            foreign,
            ..PLAIN
        });
        let what = format!("without numbers: {unnumbered}, a clock of its own: {foreign}");
        assert!(seen.given.len() > 14 * 60, "{what}: {}", seen.given.len());
        for pair in seen.given.windows(2) {
            let ((before, _), (at, behind)) = (pair[0], pair[1]);
            let since = at - START;
            assert!(
                behind < 150_000_000,
                "{what}, {since} ns: {behind} ns behind"
            );
            assert!(at - before < 100_000_000, "{what}, {since} ns: stood still");
        }
        assert!(
            seen.asked.iter().all(|ns| *ns < 150 * MS),
            "{what}: {:?}",
            seen.asked
        );
        for s in 9..14 {
            let off = seen.clicks[&s].1 - seen.moments[&s];
            assert!(off.abs() < 8_000_000, "{what}, second {s}: {off} ns apart");
        }
    }
}

/// Sound that is said to be played years late, or by more than there is any wait of: that is
/// no delay but another clock, and the pictures are shown at the delay both need. It is told
/// as apart from them.
#[test]
fn pictures_do_not_wait_for_sound_that_is_years_late() {
    for wrong in [1_798_245_272_463_500_000, 11_000 * MS] {
        let mut t: Together<i64> = Together::new(Settings::default());
        let mut end = End::new(30 * MS, 30 * MS);
        let mut given = 0;
        for k in 0..600 {
            let now = START + Ns::from(k * 20 * MS);
            if k == 150 {
                end.played = wrong;
            }
            t.picture(now - 5_000_000, now, now, k, 1);
            t.with_sound(&mut end, now);
            while t.due(now, LEAD).is_some() {
                given += 1;
            }
            let waits = t.waits().expect("pictures");
            assert!(waits.asked_ns < 100 * MS, "{k}: {waits:?}");
            assert_eq!(waits.early, 0, "{k}");
        }
        assert!(given > 590, "{given}");
        assert!(t.apart().is_some_and(|a| a.too_far));
    }
}

/// A wall's pictures wait for a late sound only where the settings say so.
#[test]
fn the_sound_raises_a_walls_delay_only_when_asked() {
    let wall = |hold| {
        go(Run {
            pictures: false,
            sound_later: 30 * MS,
            wall: Some(hold),
            ..PLAIN
        })
    };
    let seen = wall(false);
    assert!(!seen.told.expect("the wall is told").hold_pictures);
    let (pictures, sound) = *seen.delays.last().expect("a run");
    let sound = sound.expect("sound plays");
    assert_eq!(pictures, 20 * MS);
    assert!(sound > 45 * MS, "the sound at what it needs: {sound} ns");

    let seen = wall(true);
    assert!(seen.told.expect("the wall is told").hold_pictures);
    let (pictures, sound) = *seen.delays.last().expect("a run");
    let sound = sound.expect("sound plays");
    assert!(pictures > 45 * MS, "{pictures} ns");
    assert!((pictures - sound).abs() < MS, "{pictures} and {sound} ns");
}

/// A wall's source whose clock is wrong for 12 s and then right: the wall gives its moments
/// by the old figure until it has measured the new one, up to a second too late. Its pictures
/// are back at once, and its sound with them: heard at the wall's moment soon after each
/// change, at the delay it has with a clock that was right all along. Also where the sound
/// comes before its time stamps, which the sound engine never believes.
#[test]
fn a_walls_sound_is_back_with_its_pictures_after_a_wrong_clock() {
    const WALL: i64 = 60 * MS;
    for sound_later in [0, -25 * MS] {
        let wall = |wrong| {
            go(Run {
                seconds: 36,
                pictures: false,
                sound_later,
                wall: Some(false),
                wall_ns: WALL,
                measures: true,
                wrong,
                ..PLAIN
            })
        };
        let played = |seen: &Seen, s: i64| seen.delays[s as usize].1.expect("sound plays");
        let usual = played(&wall(None), 34);
        assert!((usual - WALL).abs() < 30 * MS, "{usual} ns");
        for ahead in [-1_000 * MS, 1_000 * MS, -300 * MS, 300 * MS] {
            let seen = wall(Some((ahead, 12)));
            // While it is wrong and measured, while it is right and watched, and at the end.
            for s in (8..11).chain(16..21).chain(28..35) {
                let is = played(&seen, s);
                assert!(
                    (is - usual).abs() < 12 * MS,
                    "{ahead} ns, second {s}: played at {is} ns, usually {usual}"
                );
                let heard = seen.clicks.get(&s).expect("a click").1;
                let off = heard - (START + Ns::from(s) * SECOND + Ns::from(WALL));
                assert!(
                    off.abs() < Ns::from(5 * MS),
                    "{ahead} ns, second {s}: heard {off} ns from the wall's moment"
                );
            }
        }
    }
}

/// How long after the wall's moment the click of `second` is heard, where its delay is
/// `wall` then.
fn after_the_wall(seen: &Seen, second: i64, wall: i64) -> i64 {
    let click = seen.clicks.get(&second).expect("a click").1;
    (click - (START + Ns::from(second) * SECOND + Ns::from(wall))) as i64
}

/// A wall begins with a delay of a few pictures and goes to the one it needs, is raised to
/// the most there is for a while, and goes back: each time in one step, as its pictures do.
/// Its sound is with them soon after each, not some seconds or a minute later.
#[test]
fn a_walls_sound_goes_with_every_step_of_its_delay() {
    const WALLS: &[(i64, i64)] = &[
        (0, 100 * MS),
        (600, 35 * MS),
        (12_000, 500 * MS),
        (20_000, 38 * MS),
        (26_000, 45 * MS),
        (30_000, 38 * MS),
    ];
    for unnumbered in [false, true] {
        let seen = go(Run {
            seconds: 35,
            pictures: false,
            wall: Some(false),
            walls: WALLS,
            measures: true,
            unnumbered,
            ..PLAIN
        });
        let steps = [
            (4..12, 35),
            (13..20, 500),
            (21..26, 38),
            (27..30, 45),
            (31..34, 38),
        ];
        for (seconds, wall) in steps {
            for s in seconds {
                let off = after_the_wall(&seen, s, wall * MS);
                assert!(
                    off.abs() < 6 * MS,
                    "second {s}: heard {off} ns after the wall's moment, {unnumbered}"
                );
            }
        }
    }
}

/// A wall's delay rises by far more than it was a moment after its sound began, or a moment
/// after the source paused for a second and a half: the sound goes back to where there was none
/// yet. Nothing that was sent is missing, and the count says so. What is really cut out of the
/// sound is counted there as ever: the source's blocks lost for 50 ms, a second after the start.
#[test]
fn a_walls_start_counts_nothing_as_missing() {
    const START_RISES: &[(i64, i64)] = &[(0, 100 * MS), (200, 350 * MS)];
    const RISES_AFTER_IT: &[(i64, i64)] = &[(0, 100 * MS), (5_700, 400 * MS)];
    for (walls, quiet, wall) in [
        (START_RISES, None, 350),
        (RISES_AFTER_IT, Some((4_000, 5_500)), 400),
    ] {
        let run = Run {
            seconds: 9,
            pictures: false,
            wall: Some(false),
            walls,
            quiet,
            ..PLAIN
        };
        let seen = go(run);
        for s in 6..8 {
            let off = after_the_wall(&seen, s, wall * MS);
            assert!(off.abs() < 6 * MS, "{quiet:?}, second {s}: {off} ns");
        }
        assert_eq!(seen.missing, 0, "{quiet:?}");
    }
    let cut = go(Run {
        seconds: 4,
        pictures: false,
        wall: Some(false),
        walls: START_RISES,
        quiet: Some((1_200, 1_250)),
        ..PLAIN
    });
    assert!((2_300..=2_500).contains(&cut.missing), "{}", cut.missing);
}

/// One screen by itself and one in a wall, the source's clock right: the sound has the same
/// place against the pictures, with numbers and without.
#[test]
fn a_walls_sound_is_as_close_to_its_pictures_as_a_single_screens() {
    const WALLS: &[(i64, i64)] = &[(0, 100 * MS), (600, 35 * MS)];
    for unnumbered in [false, true] {
        let single = go(Run {
            unnumbered,
            ..PLAIN
        });
        let wall = go(Run {
            pictures: false,
            wall: Some(false),
            walls: WALLS,
            measures: true,
            unnumbered,
            ..PLAIN
        });
        for s in 6..11 {
            let alone = (single.clicks[&s].1 - single.moments[&s]) as i64;
            let in_wall = after_the_wall(&wall, s, 35 * MS);
            assert!(
                (alone - in_wall).abs() < 4 * MS,
                "second {s}, {unnumbered}: {alone} ns alone, {in_wall} in a wall"
            );
        }
    }
}

/// A card that comes to hold its sound 21 ms longer while it plays, and says so: there is
/// room for that in the wall's delay, so the sound is back at the wall's moment in seconds.
#[test]
fn a_card_that_holds_its_sound_longer_leaves_a_walls_sound_in_place() {
    let seen = go(Run {
        seconds: 16,
        pictures: false,
        wall: Some(false),
        wall_ns: 60 * MS,
        holds: Some((5, 21 * MS)),
        ..PLAIN
    });
    for s in (3..5).chain(10..15) {
        let off = after_the_wall(&seen, s, 60 * MS);
        assert!(off.abs() < 6 * MS, "second {s}: {off} ns");
    }
}

/// Eight starts of one feed, taken up at any moment of its sound, with its first blocks
/// late by any time and a card that calls at any moment: the sound has the same place
/// against the pictures after each, with numbers and without.
#[test]
fn every_start_lands_on_the_same_place() {
    for unnumbered in [false, true] {
        let places: Vec<i64> = (1..=8)
            .map(|start| {
                let seen = go(Run {
                    seconds: 14,
                    unnumbered,
                    start,
                    ..PLAIN
                });
                let mut off: Vec<i64> = (9..13)
                    .map(|s| (seen.clicks[&s].1 - seen.moments[&s]) as i64)
                    .collect();
                off.sort_unstable();
                off[off.len() / 2]
            })
            .collect();
        let (least, most) = (places.iter().min(), places.iter().max());
        let apart = most.zip(least).map_or(0, |(most, least)| most - least);
        assert!(apart < 3 * MS, "{unnumbered}: {places:?}");
        assert!(places.iter().all(|ns| ns.abs() < 5 * MS), "{places:?}");
    }
}

/// Where a sound goes in, with what it says of itself set by hand.
struct End {
    need: i64,
    played: i64,
    settled: bool,
    /// How often it was taken anew, and waited for less.
    anew: u64,
    waits: u64,
    group: std::cell::Cell<i64>,
    /// How often it was to go to its group's delay at once.
    at_once: std::cell::Cell<u32>,
    /// From when on its blocks were to say what it needs, each time.
    only_since: Vec<Ns>,
}

impl End {
    fn new(need: i64, played: i64) -> End {
        End {
            need,
            played,
            settled: true,
            anew: 0,
            waits: 0,
            group: Default::default(),
            at_once: Default::default(),
            only_since: Vec::new(),
        }
    }

    fn told(&self) -> (i64, u32) {
        (self.group.get(), self.at_once.get())
    }
}

impl SoundEnd for End {
    fn how_taken(&self) -> Option<(bool, u64)> {
        Some((true, self.anew))
    }

    fn waits_anew(&self) -> u64 {
        self.waits
    }

    fn need(&mut self) -> Option<Delay> {
        Some(Delay::none().with(Part::Output, self.need))
    }

    fn settled(&self) -> bool {
        self.settled
    }

    fn played_ns(&self) -> Option<i64> {
        Some(self.played)
    }

    fn follow_group(&self, delay_ns: i64) {
        self.group.set(delay_ns);
    }

    fn group_anew(&self) {
        self.at_once.set(self.at_once.get() + 1);
    }

    fn only_since(&mut self, from: Ns) {
        self.only_since.push(from);
    }
}

/// A wall's sound that needs 120 ms longer than its pictures wait is asked after ten seconds
/// whether it needed that all the time, and a minute later again. One that is only a little
/// later is not.
#[test]
fn a_walls_sound_far_behind_is_asked_for_its_last_seconds() {
    let asked = |need: i64| {
        let mut t: Together<()> = Together::new(Settings::default());
        let mut end = End::new(need * MS, 0);
        for step in 0..1_000 {
            end.played = end.group.get();
            t.wall(40 * MS);
            t.with_sound(&mut end, START + Ns::from(step * 100 * MS));
        }
        let ms = |at: &Ns| (at - START) / Ns::from(MS);
        end.only_since.iter().map(ms).collect::<Vec<_>>()
    };
    assert_eq!(asked(160), [100, 60_100]);
    assert!(asked(70).is_empty());
}

/// Nothing comes for 60 ms, or for 12, three times, and then all of it. If the program stood still, its
/// pictures ask for no longer delay than before; if it was the network, they do.
#[test]
fn pictures_that_lay_here_while_the_program_stood_still_ask_for_nothing() {
    use idn_sound::still::{Still, StillSettings};
    let more = |program: bool, long: i64| {
        let still = std::sync::Arc::new(Still::new(StillSettings::of_a_thread()));
        let mut t: Together<()> = Together::new(Settings::default());
        t.excused_by(still.clone());
        let (mut k, mut usual) = (0i64, 0);
        for ms in 0..18_000i64 {
            let now = START + Ns::from(ms * MS);
            let mut stands = [6_000, 10_000, 14_000].iter().map(|s| *s..*s + long);
            let stands = stands.any(|s| s.contains(&ms));
            if !(stands && program) {
                still.called(now, MS);
            }
            // (One every 20 ms, 2 ms on its way.)
            while !stands && k * 20 + 2 <= ms {
                t.seen(START + Ns::from(k * 20 * MS), now, now);
                k += 1;
            }
            let delay = t.follow(now);
            if ms == 5_000 {
                usual = delay;
            }
        }
        t.follow(START + 18 * SECOND) - usual
    };
    for (long, least) in [(60, 50), (12, 8)] {
        let own = more(true, long);
        assert!(own.abs() < MS, "its own stop of {long} ms: {own} ns more");
        let network = more(false, long);
        let what = format!("the network's of {long} ms: {network} ns more");
        assert!(network > least * MS, "{what}");
    }
}

/// A wall's delay that falls by a little is gone back to slowly, with no cross-fade; once
/// the sound is left behind by more than may be, in one step or in several, it goes back at
/// once. What the sound itself needed for a moment is let go of slowly as ever.
#[test]
fn a_walls_sound_goes_back_at_once_only_when_it_is_left_far_behind() {
    let at = |s: i64| START + Ns::from(s) * SECOND;
    let mut t: Together<()> = Together::new(Settings::default());
    let mut end = End::new(30 * MS, 60 * MS);
    let mut step = |s: i64, wall: i64, need: i64| {
        // (It is played where it was told last.)
        end.played = end.group.get();
        end.need = need * MS;
        t.wall(wall * MS);
        t.with_sound(&mut end, at(s));
        let (group, at_once) = end.told();
        (group / MS, at_once)
    };
    assert_eq!(step(0, 60, 30), (60, 0));
    assert_eq!(step(1, 56, 30), (60, 0));
    assert_eq!(step(2, 53, 30), (53, 1));
    assert_eq!(step(3, 53, 30), (53, 1), "once");
    assert_eq!(
        step(4, 1_034, 30),
        (1_034, 1),
        "a rise is at once by itself"
    );
    assert_eq!(step(5, 34, 30), (34, 2));
    assert_eq!(step(6, 34, 100), (100, 2));
    assert_eq!(step(7, 34, 30), (100, 2));
}

/// What only the card's first second asked for is let go of at once in a wall, whose pictures
/// don't follow the sound: with the first need that is known to be of after it.
#[test]
fn a_walls_sound_lets_go_of_the_cards_first_second_at_once() {
    let mut t: Together<()> = Together::new(Settings::default());
    let mut end = End::new(80 * MS, 0);
    end.settled = false;
    let mut step = |ms: i64, need: i64, settled: bool| {
        end.played = end.group.get();
        (end.need, end.settled) = (need * MS, settled);
        t.wall(35 * MS);
        t.with_sound(&mut end, START + Ns::from(ms * MS));
        let (group, at_once) = end.told();
        (group / MS, at_once)
    };
    assert_eq!(step(0, 80, false), (80, 0));
    assert_eq!(step(900, 30, false), (80, 0));
    assert_eq!(step(1_000, 80, true), (80, 0));
    assert_eq!(step(1_100, 30, true), (80, 0));
    assert_eq!(step(1_300, 30, true), (35, 1));
    assert_eq!(step(2_000, 30, true), (35, 1), "once");
}

/// A wall's sound that is played later than it was told to for a second is sent there at
/// once, and again only after another second of it.
#[test]
fn a_walls_sound_played_too_late_is_sent_back() {
    let mut t: Together<()> = Together::new(Settings::default());
    let mut end = End::new(30 * MS, 56 * MS);
    for step in 0..60 {
        if step == 25 {
            end.played = 38 * MS;
        }
        t.wall(35 * MS);
        t.with_sound(&mut end, START + Ns::from(step * 100 * MS));
        let times = match step {
            0..10 => 0,
            10..21 => 1,
            _ => 2,
        };
        assert_eq!(end.told(), (35 * MS, times), "step {step}");
    }
}

/// One picture that seems 300 ms late while nothing else is known of the path raises the
/// delay of picture and sound, for the card at once. A second later it is known that no
/// picture needs it: some seconds after that both have let go of it, in one step, and
/// pictures without sound as well.
#[test]
fn a_delay_far_above_what_is_needed_is_let_go_of_within_seconds() {
    for with_sound in [true, false] {
        let mut t: Together<i64> = Together::new(Settings::default());
        let mut end = End::new(30 * MS, 30 * MS);
        let mut at_once = 0;
        for k in 0..500 {
            let now = START + Ns::from(k * 20 * MS);
            let early = if k == 60 { 300 * MS } else { 0 };
            t.picture(now - Ns::from(5 * MS + early), now, now, k, 1);
            if with_sound {
                t.with_sound(&mut end, now);
                // A card goes up at once, and holds that until it is told to let go.
                let (group, times) = end.told();
                end.played = if times > at_once {
                    group
                } else {
                    end.played.max(group)
                };
                at_once = times;
            } else {
                t.follow(now);
            }
            while t.due(now, LEAD).is_some() {}
            let asked = t.waits().expect("pictures").asked_ns;
            assert!(k != 61 || asked > 250 * MS, "{with_sound}: {asked} ns");
            assert!(k < 260 || asked < 60 * MS, "{with_sound}, {k}: {asked} ns");
        }
        assert_eq!(at_once, u32::from(with_sound), "once");
    }
}

/// A card that needs 200 ms for a moment every five seconds: its sound doesn't go down and
/// up each time. It is let go of twice within a minute, the second time later than the first.
#[test]
fn a_need_that_comes_back_is_held() {
    let mut t: Together<()> = Together::new(Settings::default());
    let mut end = End::new(30 * MS, 30 * MS);
    for k in 0..3_000 {
        end.need = if k > 0 && k % 250 == 0 { 200 } else { 30 } * MS;
        t.with_sound(&mut end, START + Ns::from(k * 20 * MS));
        end.played = end.told().0;
    }
    assert_eq!(end.told(), (200 * MS, 2));
}

/// The network brings no picture for 0.7 s, twice, and then all of them, which take 5 ms each
/// to be decoded: neither that they came late nor that they waited to be decoded makes the
/// pictures wait longer from then on. Where dead moments are learned it does.
#[test]
fn a_dead_network_makes_no_picture_wait() {
    for dead_ns in [LearnSettings::default().dead_ns, 0] {
        let mut t: Together<()> = Together::new(Settings {
            learn: LearnSettings {
                dead_ns,
                ..LearnSettings::default()
            },
            ..Settings::default()
        });
        let (mut done, mut usual) = (START, 0);
        for k in 0..60 * 20i64 {
            let stamp = START + Ns::from(k) * SECOND / 60;
            let dead = [5, 10].map(|s| (START + s * SECOND, START + s * SECOND + 700_000_000));
            let held = dead.iter().find(|(from, to)| (*from..*to).contains(&stamp));
            let came = held.map_or(stamp + 10_000_000, |(_, to)| (*to).max(stamp + 10_000_000));
            // (One after the other.)
            done = done.max(came) + 5_000_000;
            t.seen(stamp, came, done);
            if k == 60 * 4 {
                usual = t.pictures_ns();
            }
        }
        let longer = t.pictures_ns() - usual;
        let waits = t.waits().expect("pictures");
        if dead_ns > 0 {
            assert!(longer < MS, "{longer} ns longer");
            assert_eq!(waits.dead.count, 2);
        } else {
            assert!(longer > 600 * MS, "{longer} ns longer");
            assert_eq!(waits.dead.count, 0);
        }
    }
}

/// The clock goes back by an hour and keeps its name, while the sound waits for its card's
/// new first second, while it is left behind, and while it is apart from its pictures: each
/// lasts as long as ever from there on, and no hour.
#[test]
fn a_clock_that_goes_back_holds_nothing_up() {
    let hour = 3_600_000;
    let at = |ms: i64| START + Ns::from((ms + if ms < 1_000 { hour } else { 0 }) * MS);
    // The sound's need counts again soon after it was taken anew.
    let mut t: Together<()> = Together::new(Settings::default());
    let mut end = End::new(80 * MS, 80 * MS);
    t.with_sound(&mut end, at(0));
    end.anew = 1;
    t.with_sound(&mut end, at(900));
    assert_eq!(end.told().0, 0, "not yet");
    t.with_sound(&mut end, at(1_000));
    t.with_sound(&mut end, at(1_500));
    assert_eq!(end.told().0, 80 * MS);
    // The card's first second is let go of.
    let mut t: Together<()> = Together::new(Settings::default());
    let mut end = End::new(80 * MS, 80 * MS);
    end.settled = false;
    t.wall(35 * MS);
    t.with_sound(&mut end, at(0));
    end.settled = true;
    t.with_sound(&mut end, at(900));
    end.need = 30 * MS;
    t.with_sound(&mut end, at(1_000));
    t.with_sound(&mut end, at(1_500));
    assert_eq!(end.told(), (35 * MS, 1));
    // It is sent to its place, and told as apart until then.
    let mut t: Together<()> = Together::new(Settings::default());
    let mut end = End::new(30 * MS, 160 * MS);
    t.wall(35 * MS);
    t.with_sound(&mut end, at(900));
    t.with_sound(&mut end, at(1_000));
    assert_eq!(end.told().1, 0);
    t.with_sound(&mut end, at(2_100));
    assert_eq!(end.told().1, 1);
    t.with_sound(&mut end, at(6_100));
    assert!(t.apart().is_some_and(|a| a.too_far));
    // What pictures need is learned on.
    let mut t: Together<()> = Together::new(Settings::default());
    t.seen(at(900) - Ns::from(5 * MS), at(900), at(900));
    for ms in (1_000..4_000).step_by(20) {
        t.seen(at(ms) - Ns::from(70 * MS), at(ms), at(ms));
    }
    assert!(t.pictures_ns() >= 70 * MS, "{}", t.pictures_ns());
}

/// Sound that stays far from its pictures is told as that, whatever the reason; a moment of
/// it is not.
#[test]
fn sound_far_from_its_pictures_for_a_while_is_told() {
    let at = |ms: i64| START + Ns::from(ms * MS);
    let apart = |off_ms: i64, too_far| {
        Some(Apart {
            off_ns: off_ms * MS,
            too_far,
        })
    };
    let mut t: Together<()> = Together::new(Settings::default());
    assert_eq!(t.apart(), None);
    t.wall(60 * MS);
    let mut end = End::new(30 * MS, 160 * MS);
    for ms in (0..5_000).step_by(100) {
        t.with_sound(&mut end, at(ms));
        assert_eq!(t.apart(), apart(100, false), "{ms} ms");
    }
    // (Together for a moment: counted from the start again.)
    end.played = 60 * MS;
    t.with_sound(&mut end, at(5_000));
    assert_eq!(t.apart(), apart(0, false));
    end.played = -40 * MS;
    t.with_sound(&mut end, at(5_100));
    t.with_sound(&mut end, at(10_000));
    assert_eq!(t.apart(), apart(-100, false));
    t.with_sound(&mut end, at(10_100));
    assert_eq!(t.apart(), apart(-100, true));
    t.sound_gone();
    assert_eq!(t.apart(), None);

    // Off a wall the pictures follow the sound, as far as there is room for them to wait.
    let mut t: Together<()> = Together::new(Settings {
        most_wait_ns: 300 * MS,
        ..Settings::default()
    });
    let mut end = End::new(1_000 * MS, 1_000 * MS);
    t.with_sound(&mut end, at(0));
    assert_eq!(t.apart(), None, "no pictures");
    t.picture(START, at(3), at(3), (), 1);
    t.with_sound(&mut end, at(10));
    assert_eq!(t.apart(), apart(1_000 - 3 - 300, false));
}

#[test]
fn pictures_alone_and_sound_alone_wait_for_nobody() {
    let seen = go(Run {
        sound: false,
        ..PLAIN
    });
    assert!(seen.clicks.is_empty());
    let (pictures, sound) = *seen.delays.last().expect("a run");
    assert_eq!(sound, None);
    assert!((21 * MS..25 * MS).contains(&pictures), "{pictures} ns");
    for s in 3..11 {
        let shown = seen.flashes[&s] - (START + Ns::from(s) * SECOND);
        let off = shown - Ns::from(pictures);
        assert!(off.abs() <= Ns::from(REFRESH), "second {s}: off by {off}");
    }

    let seen = go(Run {
        pictures: false,
        ..PLAIN
    });
    assert!(seen.flashes.is_empty());
    let sound = seen.delays.last().and_then(|d| d.1).expect("sound plays");
    let need = seen.need.expect("a need").total_ns();
    assert!((sound - need).abs() < MS, "played {sound}, needs {need} ns");
    for s in 3..11 {
        let heard = seen.clicks[&s].1 - (START + Ns::from(s) * SECOND);
        assert!((heard - Ns::from(sound)).abs() < MS as Ns, "second {s}");
    }
}

/// Another maker's sound comes without numbers: it is counted by the engine's one rule. A
/// hole in its stamps is counted in, a stall of the network isn't, and a source that paused
/// for longer than a second begins anew.
#[test]
fn sound_without_numbers_is_counted() {
    let mut c = Counted::default();
    let ms = |n: i64| Ns::from(n * MS);
    let at = 100 * SECOND;
    let stamp = |n: i64| Some(7 * SECOND + ms(n));
    assert_eq!(c.account(stamp(0), RATE, 480, at).first, 0);
    let a = c.account(stamp(10), RATE, 480, at + ms(10));
    assert_eq!(a.first, 480);
    // 400 ms with nothing, then everything at once.
    assert_eq!(c.account(stamp(20), RATE, 480, at + ms(410)).first, 960);
    assert_eq!(c.account(stamp(30), RATE, 480, at + ms(410)).first, 1_440);
    // The source itself paused for half a second, then for two.
    let b = c.account(stamp(540), RATE, 480, at + ms(910));
    assert_eq!((b.first, b.clock), (1_920 + 24_000, a.clock));
    let b = c.account(stamp(2_550), RATE, 480, at + ms(2_920));
    assert_eq!(b.first, 0);
    assert_ne!(b.clock, a.clock);
}

/// Stamps no clock here knows are placed by when the pictures come, and again when the
/// source's clock is set.
#[test]
fn unknown_stamps_are_placed_by_their_arrival() {
    let mut s = Stamps::default();
    let none = |_: Ns| None;
    let mut z = 1;
    for k in 0..600i64 {
        let taken = START + Ns::from(k) * SECOND / 60;
        let set = if k >= 300 { 3_600 * SECOND } else { 0 };
        let came = taken + (unit(&mut z) * 4e6) as Ns;
        let (at, _) = s.place(Some(taken - 900 * SECOND + set), None, came, None, none);
        // Never far from the earliest arrival, whatever this one's lateness.
        if !(300..330).contains(&k) && k > 30 {
            assert!((at - taken).abs() < 1_000_000, "{k}: {}", at - taken);
        }
    }
    // A stamp that says nothing: when it came.
    assert_eq!(s.place(None, None, START, None, none).0, START);
}

/// A picture is handed over at its moment and not before, and at once when the clock was
/// changed under it.
#[test]
fn pictures_wait_for_their_moment() {
    let mut t: Together<&str> = Together::new(Settings {
        settle_ns: 0,
        screen_ns: 10 * MS,
        ..Settings::default()
    });
    let came = START + 3_000_000;
    t.picture(START, came, came, "a", 1);
    let delay = Ns::from(t.pictures_ns());
    // The screen takes 10 ms itself: put there that much sooner.
    let put = START + delay - 10_000_000;
    assert_eq!(t.next(0), Some(put));
    assert_eq!(t.due(put - 1, 0), None);
    assert_eq!(t.due(put, 0), Some((put, "a")));
    t.picture(START + SECOND, came + SECOND, came + SECOND, "b", 1);
    t.begin_again();
    assert_eq!(t.due(5, 0).map(|p| p.1), Some("b"));
    assert_eq!(t.next(0), None);
}

/// Pictures for ten seconds, `fps` of them a second, that are asked to wait a second and,
/// from the sixth second on, 100 ms: each is given once and in order, and at the rate they
/// come at, though there isn't room to wait that long; and at its moment again once there is.
fn all_are_shown(fps: i64, settings: Settings) {
    const LARGE: usize = 1_000;
    let mut t: Together<i64> = Together::new(settings);
    t.wall(SECOND as i64);
    let stamp = |k: i64| START + Ns::from(k) * SECOND / Ns::from(fps);
    let period = SECOND / Ns::from(fps);
    let mut z = 7;
    // (Ready 10 to 12 ms after its stamp.)
    let ready: Vec<Ns> = (0..10 * fps)
        .map(|k| stamp(k) + 10_000_000 + (unit(&mut z) * 2e6) as Ns)
        .collect();
    let mut given: Vec<(Ns, i64)> = Vec::new();
    let (mut next, mut early) = (0, 0);
    for ms in 0..11_000 {
        let now = START + Ns::from(ms * MS);
        if ms == 6_000 {
            let waits = t.waits().expect("pictures");
            assert!(waits.possible_ns < waits.asked_ns, "{fps}: {waits:?}");
            assert!(waits.early > 4 * fps as u64, "{fps}: {waits:?}");
            early = waits.early;
            t.wall(100 * MS);
        }
        while ready.get(next).is_some_and(|at| *at <= now) {
            t.picture(stamp(next as i64), ready[next], now, next as i64, LARGE);
            next += 1;
        }
        while let Some(picture) = t.due(now, LEAD) {
            given.push(picture);
        }
    }
    assert!(given.iter().map(|g| g.1).eq(0..10 * fps), "{fps}: one lost");
    for pair in given.windows(2) {
        let [(a, _), (b, k)] = [pair[0], pair[1]];
        assert!(b >= a, "{fps}: picture {k} before the last");
        // (When the wait becomes shorter, those that have waited longer all go at once.)
        let waits_less = stamp(k) > START + 5 * SECOND && b < START + 6_200_000_000;
        if k > fps && !waits_less {
            assert!(
                (b - a - period).abs() < 4_000_000,
                "{fps}: {k} after {}",
                b - a
            );
        }
    }
    for &(at, k) in given.iter().filter(|g| stamp(g.1) >= START + 7 * SECOND) {
        assert_eq!(at, stamp(k) + 100_000_000, "{fps}: picture {k}");
    }
    let waits = t.waits().expect("pictures");
    assert_eq!(waits.early, early, "{fps}: none early any more");
}

#[test]
fn with_too_long_a_wait_asked_for_every_picture_is_still_shown() {
    for fps in [30, 60, 120] {
        // Room for 300 ms, then for so many pictures.
        all_are_shown(
            fps,
            Settings {
                most_wait_ns: 300 * MS,
                ..Settings::default()
            },
        );
        all_are_shown(
            fps,
            Settings {
                most_bytes: 24_000,
                ..Settings::default()
            },
        );
    }
}

/// More memory taken than there may be at one blow: the oldest go at once, none is lost.
#[test]
fn pictures_that_became_larger_go_at_once() {
    let mut t: Together<i64> = Together::new(Settings {
        most_bytes: 100,
        ..Settings::default()
    });
    t.wall(SECOND as i64);
    for k in 0..4 {
        t.picture(START + Ns::from(k), START, START, k, 60);
    }
    assert!(t.next(LEAD).is_some_and(|at| at < START));
    let given: Vec<i64> = std::iter::from_fn(|| t.due(START, LEAD))
        .map(|g| g.1)
        .collect();
    assert!(
        given.len() >= 3 && given.iter().copied().eq(0..given.len() as i64),
        "{given:?}"
    );
}

/// A source that says it is on the site's clock and is half a second behind or ahead of it:
/// once it isn't believed, its picture and sound are together, and so they are when its clock
/// was set right, before it is believed again and after.
#[test]
fn a_wrong_clock_pulls_nothing_apart() {
    for ahead in [-500 * MS, 500 * MS] {
        let seen = go(Run {
            seconds: 30,
            wrong: Some((ahead, 12)),
            ..PLAIN
        });
        at_the_same_moment(&seen, 5..12);
        at_the_same_moment(&seen, 16..22);
        at_the_same_moment(&seen, 25..29);
    }
}

/// The same source: what was learned while its clock was wrong is let go of, by its sound and
/// its pictures alike. A few seconds after each change both are at the usual delay.
#[test]
fn a_wrong_clock_leaves_no_delay_behind() {
    for ahead in [-500 * MS, 500 * MS] {
        let seen = go(Run {
            seconds: 30,
            wrong: Some((ahead, 12)),
            ..PLAIN
        });
        for second in [6, 11, 16, 21, 26, 28] {
            let (pictures, sound) = seen.delays[second];
            let sound = sound.expect("sound plays");
            assert!(
                pictures < 60 * MS,
                "{ahead}, {second}: pictures {pictures} ns"
            );
            assert!(sound < 60 * MS, "{ahead}, {second}: sound {sound} ns");
        }
    }
}

/// A source whose clock is 300 ms ahead, on a machine that is told the site's clock only
/// after three seconds. Right then, while its sound and its pictures are taken anew, both are
/// late for one second. That is waited for while nothing else is known of the way. A few
/// seconds later both are at their usual delay again, not half a minute later; and in a wall
/// the sound is with the wall's pictures.
#[test]
fn a_late_second_while_the_clocks_are_told_leaves_no_delay_behind() {
    const WALL: i64 = 28 * MS;
    let run = |late: &'static [i64], wall: Option<bool>| {
        go(Run {
            seconds: 18,
            pictures: wall.is_none(),
            wrong: Some((300 * MS, 60)),
            told: 3_000,
            late,
            wall,
            wall_ns: WALL,
            measures: wall.is_some(),
            ..PLAIN
        })
    };
    let usual = run(&[], None).delays.last().expect("a run").0;
    for late in [&[3], &[4], &[5]] {
        let seen = run(late, None);
        at_the_same_moment(&seen, 10..17);
        for (pictures, sound) in &seen.delays[9..] {
            let sound = sound.expect("sound plays");
            assert!(
                (pictures - usual).abs() < 6 * MS && (sound - usual).abs() < 6 * MS,
                "{late:?}: pictures {pictures} ns, sound {sound} ns, usually {usual}"
            );
        }
        let wall = run(late, Some(false));
        for second in 10..17 {
            let off = after_the_wall(&wall, second, WALL);
            assert!(
                off.abs() < 4 * MS,
                "{late:?}, second {second}: heard {off} ns after the wall's moment"
            );
        }
    }
}

/// Sound that is taken as before but waited for less: the delay of both begins anew with what
/// is needed now, and the sound goes there at once. Let go of again right after that, it goes
/// there slowly until three seconds have passed, and then at once if it is still not there.
#[test]
fn sound_that_is_waited_for_less_takes_its_pictures_with_it() {
    let mut t: Together<()> = Together::new(Settings::default());
    let mut end = End::new(60 * MS, 60 * MS);
    let mut step = |tenth: i64, need: i64, waits: u64| {
        (end.need, end.waits) = (need * MS, waits);
        if tenth == 3 {
            // (The card has gone there.)
            end.played = 30 * MS;
        }
        t.with_sound(&mut end, START + Ns::from(tenth * 100 * MS));
        end.told()
    };
    assert_eq!(step(0, 60, 0), (60 * MS, 0));
    assert_eq!(step(1, 30, 0), (60 * MS, 0), "held");
    // (Nothing is known of what it needs until the card has played by it.)
    assert_eq!(step(2, 60, 1), (0, 1));
    assert_eq!(step(3, 30, 1), (0, 1));
    assert_eq!(step(5, 30, 1), (30 * MS, 1));
    assert_eq!(step(6, 25, 1), (30 * MS, 1), "held again");
    assert_eq!(step(7, 25, 2), (0, 1), "so soon after: not at once");
    assert_eq!(step(10, 25, 2), (25 * MS, 1));
    assert_eq!(step(31, 25, 2), (25 * MS, 1));
    assert_eq!(
        step(33, 25, 2),
        (25 * MS, 2),
        "three seconds after the first"
    );
    assert_eq!(step(100, 29, 3), (0, 3));
    assert_eq!(step(103, 29, 3), (29 * MS, 3));
    assert_eq!(step(200, 29, 3), (29 * MS, 3), "once each time");
}

/// The sound lets go of its wait a moment before its pictures do, as after a program's start:
/// both go down in one step, with the later of the two.
#[test]
fn sound_and_pictures_that_let_go_one_after_the_other_go_down_once() {
    let mut t: Together<()> = Together::new(Settings {
        learn: LearnSettings::default().just_started(),
        ..Settings::default()
    });
    let mut end = End::new(48 * MS, 48 * MS);
    let mut at_once = 0;
    for k in 0..800i64 {
        let now = START + Ns::from(k * 20 * MS);
        // (Late in two of the first seconds after the pictures' own first one.)
        let late = if [70, 150].contains(&k) { 40 } else { 0 };
        t.seen(now - Ns::from((5 + late) * MS), now, now);
        if k == 540 {
            (end.need, end.waits) = (20 * MS, 1);
        }
        t.with_sound(&mut end, now);
        let (group, times) = end.told();
        end.played = if times > at_once {
            group.max(end.need)
        } else {
            end.played.max(group)
        };
        at_once = times;
        assert!(!(200..=540).contains(&k) || end.played >= 48 * MS, "{k}");
    }
    assert_eq!(at_once, 1);
    assert!(end.played < 30 * MS, "{} ns", end.played);
}

/// Pictures alone, whose stamps are half a second off: held to the same limits as sound, and
/// shown by their arrivals at the usual delay until the stamps have been right for a while.
#[test]
fn pictures_alone_with_a_wrong_clock_are_shown_as_they_come() {
    for ahead in [-500 * MS, 500 * MS] {
        let seen = go(Run {
            seconds: 30,
            sound: false,
            wrong: Some((ahead, 12)),
            ..PLAIN
        });
        for second in (4..12).chain(15..22).chain(25..29) {
            let stamp = START + Ns::from(second) * SECOND;
            let shown = seen.flashes.get(&second).expect("a flash") - stamp;
            assert!(
                (0..Ns::from(60 * MS)).contains(&shown),
                "{ahead}, {second}: shown after {shown} ns"
            );
            let pictures = seen.delays[second as usize].0;
            assert!(pictures < 40 * MS, "{ahead}, {second}: {pictures} ns");
        }
    }
}

/// The source's clock is set, as its sound tells: pictures placed beside the sound begin
/// anew, and one that came between is known to have been placed wrong. Pictures placed by
/// site time have nothing to do with it, while the sound is taken by its numbers too.
#[test]
fn a_clock_that_was_set_is_told_by_the_sound() {
    let ms = |n: i64| Ns::from(n * MS);
    for by_numbers in [false, true] {
        let how = Some((by_numbers, 0));
        let mut s = Stamps::default();
        assert!(!s.sound(Some(START), START, how), "the first");
        let set = ms(-300);
        let place = |s: &mut Stamps, at: Ns, set: Ns| {
            s.place(Some(at + set), Some(at), at + ms(5), how, Some)
        };
        assert_eq!(place(&mut s, START, 0), (START, false));
        assert!(!s.sound(Some(START + ms(10)), START + ms(10), how));
        if !by_numbers {
            let early = place(&mut s, START + ms(16), set);
            assert_eq!(early, (START + ms(16) + set, false));
        }
        let told = s.sound(Some(START + ms(20) + set), START + ms(20), how);
        assert_eq!(told, !by_numbers);
        let next = place(&mut s, START + ms(33), set);
        assert_eq!(next, (START + ms(33), !by_numbers));
        assert!(!s.sound(Some(START + ms(30) + set), START + ms(30), how));
        assert_eq!(place(&mut s, START + ms(50), set), (START + ms(50), false));
    }
    // Pictures by site time, and then sound that isn't taken by it: told once.
    let mut s = Stamps::default();
    let alone = s.place(Some(START), Some(START), START + ms(5), None, Some);
    assert_eq!(alone, (START, false));
    let how = Some((false, 0));
    assert!(s.sound(Some(START), START + ms(300), how));
    assert!(!s.sound(Some(START + ms(10)), START + ms(310), how));
}

/// The sound's judgement is the pictures': by site time while its numbers are taken as they
/// are, beside the sound while they aren't; a clock found to have been set is told too.
#[test]
fn pictures_are_placed_as_their_sound_is() {
    let mut s = Stamps::default();
    s.sound(Some(START), START, None);
    let here = |t: Ns| Some(t + 500_000_000);
    let stamp = START - 500_000_000;
    let place = |s: &mut Stamps, how| s.place(Some(stamp), Some(stamp), START, how, here);
    assert_eq!(place(&mut s, Some((true, 0))), (stamp, false));
    assert_eq!(place(&mut s, Some((false, 1))), (START, true));
    assert_eq!(place(&mut s, Some((false, 1))), (START, false));
    assert_eq!(place(&mut s, Some((false, 2))), (START, true));
    assert_eq!(place(&mut s, Some((true, 3))), (stamp, true));
}
