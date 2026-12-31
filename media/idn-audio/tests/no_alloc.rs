//! The sound threads of a desk on the sound engine take no memory and give none back,
//! from their first block on: the input card's callback, the desk's own thread and the
//! output card's callback. A change to what they run is made ready elsewhere, and what it
//! replaced is freed elsewhere. And none of them waits: not for whoever makes a change,
//! and not for an output that stands still.
//!
//! Everything runs on pretend time and without a card: the time is handed to each call.
//! What a test counts is only what those three do; making a change and receiving a source
//! happen on the same thread here, and are not counted.

use idn_audio::timed::{TimedIn, TimedOut, ends, set_led};
use idn_audio::timed_desk::{DeskCards, DeskSide, Due, Moment, TakingEnd};
use idn_open_protocol::api::AudioBlock;
use idn_sound::delay::NetWait;
use idn_sound::fit::FitSettings;
use idn_sound::lead::Lead;
use idn_sound::time::{Account, Clock, start_of};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::mpsc;
use std::time::Duration;

const RATE: u32 = 48_000;
const BLOCK: usize = 64;
/// The number of the first sample: on the grid of blocks.
const BASE: i64 = 48_000_000;
/// The desk's inputs and outputs. The card is on the first two inputs.
const INPUTS: usize = 24;
const OUTPUTS: usize = 4;
/// How long after a call the output card's block is heard, in nanoseconds.
const LATENCY: i64 = 2_000_000;
/// The site's clock, and another.
const SITE: Clock = Clock::Site(1);
const OTHER: Clock = Clock::Site(2);

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

/// The system's allocator, with what a thread asks of it counted while that thread's
/// `COUNTING` is on.
struct Counted;

fn count() {
    // (Not while a thread ends, when its own cells are gone.)
    let _ = COUNTING.try_with(|on| {
        if on.get() {
            let _ = COUNT.try_with(|n| n.set(n.get() + 1));
        }
    });
}

// SAFETY: every block comes from and goes back to `System` with the caller's layout;
// the counting neither allocates nor panics.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller's layout, passed on.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        count();
        // SAFETY: `p` came from `System` with this layout.
        unsafe { System.dealloc(p, layout) }
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        count();
        // SAFETY: `p` came from `System` with this layout.
        unsafe { System.realloc(p, layout, new) }
    }
}

#[global_allocator]
static COUNTED: Counted = Counted;

/// What `run` gives, and how often it asked for memory, gave some back or had some moved.
fn asked<R>(run: impl FnOnce() -> R) -> (R, u64) {
    COUNT.with(|n| n.set(0));
    COUNTING.with(|on| on.set(true));
    let given = run();
    COUNTING.with(|on| on.set(false));
    (given, COUNT.with(Cell::get))
}

/// Noise in which every sample follows from its own number.
fn noise(n: i64) -> f32 {
    let mut z = (n as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 40) as f32 / (1u64 << 24) as f32 - 0.5
}

/// How much [`rising`] rises with each sample.
const RISE: f64 = 0.9 / 480_000.0;

/// A level that rises slowly and never falls, so what is heard tells when it was taken.
fn rising(n: i64) -> f32 {
    ((n - BASE) as f64 * RISE) as f32
}

/// A source on the network.
struct Source {
    name: &'static str,
    channels: usize,
    map: Vec<(usize, u16)>,
    /// How far its numbers lie behind the clock it says it is on, in samples.
    behind: i64,
    silent: bool,
}

impl Source {
    /// On the desk's input `input`.
    fn new(name: &'static str, input: u16) -> Self {
        Self {
            name,
            channels: 2,
            map: vec![(0, input)],
            behind: 0,
            silent: false,
        }
    }
}

const NAMES: [&str; 8] = ["A", "B", "C", "D", "E", "F", "G", "H"];

fn eight_sources() -> Vec<Source> {
    NAMES
        .into_iter()
        .zip(2..)
        .map(|(name, input)| Source::new(name, input))
        .collect()
}

/// A desk with an input card and an output card, on pretend time.
struct Rig {
    cards: DeskCards,
    /// (An `Option` so that a test can end it and start another.)
    desk: Option<DeskSide>,
    card: TakingEnd,
    speaker: TimedOut,
    sound: fn(i64) -> f32,
    clock: Clock,
    /// The number of the running block, and its first sample's.
    k: u64,
    first: i64,
    planar: Vec<Vec<f32>>,
    outs: Vec<Vec<f32>>,
    mix: Vec<f32>,
}

impl Rig {
    fn new(sound: fn(i64) -> f32) -> Self {
        Self::with_output(sound, |card| card)
    }

    fn with_output(sound: fn(i64) -> f32, output: impl FnOnce(TimedIn) -> TimedIn) -> Self {
        Self::on(DeskCards::new(RATE, BLOCK, 2), sound, output)
    }

    fn on(
        cards: DeskCards,
        sound: fn(i64) -> f32,
        output: impl FnOnce(TimedIn) -> TimedIn,
    ) -> Self {
        let cards = cards.with_outputs(OUTPUTS);
        let card = cards.capture_end();
        let (into, speaker) = ends(RATE, 2);
        cards.set_output(Some((output(into), 2)));
        let desk = cards.desk_side();
        Self {
            cards,
            desk: Some(desk),
            card,
            speaker,
            sound,
            clock: SITE,
            k: 0,
            first: BASE,
            planar: vec![vec![0.0; BLOCK]; INPUTS],
            outs: vec![vec![0.0; BLOCK]; OUTPUTS],
            mix: vec![0.0; 2 * BLOCK],
        }
    }

    /// The running block's sound is handed over a fifth of a millisecond after its end.
    fn now(&self) -> Moment {
        let now = start_of(self.first + BLOCK as i64, RATE) + 200_000;
        Moment {
            mono: now as i64,
            now,
            clock: self.clock,
        }
    }

    fn row(&self, behind: i64) -> Vec<f32> {
        (0..BLOCK as i64)
            .map(|i| (self.sound)(self.first - behind + i))
            .collect()
    }

    fn account(&self, behind: i64) -> Account {
        Account::taken(self.first - behind, RATE, self.clock).after(1_333_333)
    }

    /// The running block of a source arrives. (Not counted: its receiving thread.)
    fn arrives(&self, s: &Source) -> bool {
        let row = if s.silent {
            vec![0.0; BLOCK]
        } else {
            self.row(s.behind)
        };
        let channels = vec![row; s.channels];
        let account = self.account(s.behind);
        self.cards.net_arrived_at(
            s.name,
            (&account, None),
            &channels,
            &s.map,
            None,
            self.now(),
        )
    }

    /// The input card's callback. Gives how often it asked for memory.
    fn take(&mut self) -> u64 {
        let block = AudioBlock::new(RATE, vec![self.row(0); 2]);
        let (account, now) = (self.account(0), self.now());
        asked(|| self.card.block_at(&block, &account, now)).1
    }

    /// The desk's block: its inputs to its outputs, one for one.
    fn desk(&mut self) -> (Due, u64) {
        let (k, now) = (self.k, self.now());
        let desk = self.desk.as_mut().expect("a desk");
        let (planar, outs) = (&mut self.planar, &mut self.outs);
        asked(|| {
            let due = desk.look(k, now).expect("its sound is there");
            for input in planar.iter_mut() {
                input.fill(0.0);
            }
            desk.read(&due, planar, 0);
            desk.read_net(&due, planar);
            for (out, input) in outs.iter_mut().zip(planar.iter()) {
                out.copy_from_slice(input);
            }
            desk.play_at(&due, outs, 0, now);
            due
        })
    }

    /// The output card's callback.
    fn play(&mut self) -> u64 {
        let now = self.now();
        self.mix.fill(0.0);
        let (speaker, mix) = (&mut self.speaker, &mut self.mix);
        asked(|| speaker.add_at(mix, 2, LATENCY, now.now, now.clock)).1
    }

    fn next(&mut self) {
        self.k += 1;
        self.first += BLOCK as i64;
    }

    /// One block of everything: gives how often the three sound threads asked for memory.
    fn block(&mut self) -> u64 {
        let taking = self.take();
        let (due, desk) = self.desk();
        assert_eq!(due.first, self.first, "no block is left out");
        let playing = self.play();
        self.next();
        taking + desk + playing
    }

    /// Whether the output card's last block had sound in it.
    fn heard(&self) -> bool {
        self.mix.iter().any(|x| *x != 0.0)
    }
}

/// The counting itself counts: a test that could not fail proves nothing.
#[test]
fn an_allocation_is_counted() {
    assert!(asked(|| drop(std::hint::black_box(vec![0u8; 64]))).1 >= 2);
    assert_eq!(asked(|| ()).1, 0);
}

/// From the first block on, with a card in, a card out and eight sources.
#[test]
fn a_desks_sound_threads_take_no_memory() {
    let mut rig = Rig::new(noise);
    let sources = eight_sources();
    for b in 0..2_000 {
        for s in &sources {
            assert!(rig.arrives(s), "played by its numbers");
        }
        assert_eq!(rig.block(), 0, "block {b}");
    }
    assert!(rig.heard());
    assert_eq!(
        rig.cards.counts(),
        (0, 0),
        "nothing missing, all waited for"
    );
    let state = rig.cards.net_state();
    assert_eq!(state.len(), 8);
    for s in &state {
        assert!(s.delay_ms > 0.0, "{} is played", s.source);
        assert_eq!(s.clock, "measured");
    }
    // The card's sound and each source's have reached the desk's inputs.
    for (i, input) in rig.planar.iter().take(10).enumerate() {
        assert!(input.iter().any(|x| *x != 0.0), "input {i}");
    }
}

/// More sources than the desk's thread had room for at first: all are played, and the
/// larger room is made where they arrive.
#[test]
fn more_sources_than_there_was_room_for_take_no_memory() {
    let cards = DeskCards::new(RATE, BLOCK, 2).with_first_room(3);
    let mut rig = Rig::on(cards, noise, |card| card);
    let mut sources = Vec::new();
    for b in 0..1_200 {
        // (One more every 20 blocks, then the last eight at once.)
        if b % 20 == 0 && sources.len() < 8 {
            sources.push(Source::new(NAMES[sources.len()], 2 + sources.len() as u16));
        } else if b == 400 {
            let more = ["I", "J", "K", "L", "M", "N", "O", "P"];
            sources.extend(more.into_iter().zip(10..).map(|(n, i)| Source::new(n, i)));
        }
        for s in &sources {
            assert!(rig.arrives(s), "played by its numbers");
        }
        assert_eq!(rig.block(), 0, "block {b}");
    }
    let state = rig.cards.net_state();
    assert_eq!(state.len(), 16);
    assert!(state.iter().all(|s| s.delay_ms > 0.0), "all are played");
    for (i, input) in rig.planar.iter().take(18).enumerate() {
        assert!(input.iter().any(|x| *x != 0.0), "input {i}");
    }
}

/// Everything that can change while the desk runs, one after another.
#[test]
fn changes_while_running_take_no_memory_on_the_sound_threads() {
    let mut rig = Rig::new(noise);
    let mut sources = eight_sources();
    let mut found = Vec::new();
    for b in 0..3_200 {
        match b {
            // A source comes, and one goes.
            200 => sources.push(Source::new("new", 12)),
            400 => {
                sources.retain(|s| s.name != "B");
                rig.cards.net_gone("B");
            }
            // One's clock is set wrong, half a second back: believed at first, then found
            // out and taken by its arrivals.
            600 => sources[1].behind = i64::from(RATE) / 2,
            // Settings.
            700 => rig.cards.set_tie_after(0),
            750 => rig.cards.set_net_wait(NetWait::Ceiling(10_000_000)),
            775 => rig.cards.set_net_wait(NetWait::Fixed(5_000_000)),
            800 => rig.cards.set_net_wait(NetWait::Auto),
            850 => {
                // (More than any room made ahead for such a list.)
                let pairs: Vec<_> = (0..600u16).map(|i| (i % 20, (i + 1) % 20)).collect();
                rig.cards.set_pairs(&pairs);
            }
            900 => sources[2].map = (0..600u16).map(|i| (0, 2 + i % 20)).collect(),
            950 => rig.cards.set_pairs(&[]),
            1_000 => sources[2].map = vec![(1, 4)],
            // A quiet one: its delay may fall at once.
            1_050 => sources[3].silent = true,
            1_150 => sources[3].silent = false,
            // The output card closes, and another is opened.
            1_200 => rig.cards.set_output(None),
            1_210 => {
                let (into, speaker) = ends(RATE, 2);
                rig.cards.set_output(Some((into, 2)));
                rig.speaker = speaker;
            }
            // Another input card.
            1_500 => rig.card = rig.cards.capture_end(),
            // A source with another number of channels.
            1_650 => sources[4].channels = 1,
            // A route from another of its channels is added.
            1_660 => {
                sources[5].channels = 3;
                sources[5].map.push((2, 14));
            }
            // Many go at once, and come back.
            1_700 => {
                for name in NAMES {
                    rig.cards.net_gone(name);
                }
            }
            2_600 => {
                let state = rig.cards.net_state();
                let wrong = state.iter().find(|s| s.source == "C").expect("C");
                assert_eq!(wrong.clock, "not_believed");
                assert!(state.iter().all(|s| s.source != "B"));
                assert!(state.iter().all(|s| s.delay_ms > 0.0), "all are played");
                assert!(rig.heard(), "on the new card");
                assert_eq!(rig.cards.counts(), (0, 0), "from the new card too");
            }
            // The site's clock is another.
            2_700 => rig.clock = OTHER,
            _ => {}
        }
        for s in &sources {
            rig.arrives(s);
        }
        match rig.block() {
            0 => {}
            n => found.push((b, n)),
        }
    }
    assert!(found.is_empty(), "(block, how often it asked): {found:?}");
    assert!(rig.heard());
}

/// The card that leads the timeline is also the one that plays: its own numbers play with
/// no converter. When the site's clock comes and goes the other way of playing takes over,
/// and neither is made then.
#[test]
fn a_leading_card_that_stops_leading_takes_no_memory() {
    let mut rig = Rig::with_output(noise, TimedIn::on_the_leading_card);
    let mut found = Vec::new();
    for stretch in 0..6u64 {
        let clock = if stretch % 2 == 0 {
            let (lead, led) = Lead::new(RATE, 100 + stretch, FitSettings::default());
            set_led(Some(led), lead.clock());
            lead.clock()
        } else {
            set_led(None, rig.clock);
            SITE
        };
        rig.clock = clock;
        for b in 0..300 {
            match rig.block() {
                0 => {}
                n => found.push((stretch, b, n)),
            }
        }
        assert!(rig.heard(), "stretch {stretch}");
        if stretch % 2 == 0 {
            // With no converter, what is heard is what was taken, sample for sample.
            let last = rig.mix.iter().step_by(2).copied().collect::<Vec<_>>();
            let end = rig.first;
            let same = (end - 2_000..end).any(|n| {
                last.iter()
                    .enumerate()
                    .all(|(i, x)| *x == noise(n + i as i64))
            });
            assert!(same, "stretch {stretch}: played as it is");
        }
    }
    set_led(None, rig.clock);
    assert!(
        found.is_empty(),
        "(stretch, block, how often it asked): {found:?}"
    );
}

/// By how many samples what is heard lies behind the moment it is heard: from the level of
/// each sample of a card's block ([`rising`]) that was asked for at `now`.
fn behind(mix: &[f32], now: &Moment) -> Vec<f64> {
    let heard = (now.now + i128::from(LATENCY) - start_of(BASE, RATE)) as f64;
    let heard = heard * f64::from(RATE) / 1e9;
    mix.iter()
        .step_by(2)
        .enumerate()
        .map(|(i, x)| heard + i as f64 - f64::from(*x) / RISE)
        .collect()
}

/// One output's callback is not called for two seconds. The desk's blocks and another
/// output of the same sound go on as before; and when the calls come again, that output
/// plays what is due then, not the two seconds it missed.
#[test]
fn a_stalled_output_harms_only_itself() {
    let mut rig = Rig::new(rising);
    // (The desk hands its sound to one card; the second output here gets the same blocks
    // the same way.)
    let (mut second_in, mut second) = ends(RATE, 2);
    let mut second_mix = vec![0.0f32; 2 * BLOCK];
    let (stalls, returns, end) = (2_250, 3_750, 5_250);
    let (mut before, mut second_before) = (0.0, 0.0);
    let mut level = 0.0f32;
    let mut old = 0;
    for b in 0..end {
        let now = rig.now();
        assert_eq!(rig.take(), 0);
        let (due, asked_for) = rig.desk();
        assert_eq!((due.first, asked_for), (rig.first, 0), "block {b}");
        assert!(!due.stepped);
        assert_eq!(rig.outs[0], rig.row(0), "the desk's sound is whole");
        second_in.arrived_at(&rig.account(0), &rig.outs[..2], now.now, now.clock);

        second_mix.fill(0.0);
        second.add_at(&mut second_mix, 2, LATENCY, now.now, now.clock);
        if b + 1 == stalls {
            second_before = behind(&second_mix, &now)[0];
        }
        if b >= stalls {
            for late in behind(&second_mix, &now) {
                let more = late - second_before;
                assert!(more.abs() < 24.0, "block {b}: {more} samples off");
            }
            for x in second_mix.iter().step_by(2) {
                assert!(*x > level - 1e-4, "block {b}: a hole");
                level = *x;
            }
        }

        if !(stalls..returns).contains(&b) {
            assert_eq!(rig.play(), 0, "block {b}");
        }
        if b + 1 == stalls {
            before = behind(&rig.mix, &now)[0];
            assert!((0.0..1_000.0).contains(&before), "{before} samples");
        }
        if b >= returns {
            let late = behind(&rig.mix, &now);
            if b < returns + 75 {
                // Its first calls only tell the time: silence, then it comes in.
                let heard = rig.mix.iter().step_by(2).zip(&late);
                old += heard
                    .filter(|(x, late)| **x != 0.0 && **late > before + 4_800.0)
                    .count();
            } else {
                for late in late {
                    let more = late - before;
                    // (Less is fine: what its path was given at the start for want of
                    // knowing better is no longer needed.)
                    assert!((-150.0..48.0).contains(&more), "block {b}: {more} samples");
                }
            }
        }
        rig.next();
    }
    // (Sound that fades in passes through every level below its own, for a moment.)
    assert!(old < 960, "{old} samples of old sound");
    assert_eq!(rig.cards.counts(), (0, 0));
}

/// Another thread stands still in the middle of a change, with every lock in its hands that
/// is ever taken off the sound threads, and changes of every kind wait to be taken: a
/// hundred blocks run all the same, and the changes are taken once it goes on.
#[test]
fn no_sound_thread_waits_for_a_change_in_the_middle() {
    let mut rig = Rig::new(noise);
    let sources = eight_sources();
    for _ in 0..100 {
        for s in &sources {
            rig.arrives(s);
        }
        rig.block();
    }
    // Changes the desk's thread has not seen yet.
    rig.cards.net_gone("B");
    rig.cards.set_pairs(&[(2, 4)]);
    rig.arrives(&Source::new("new", 12));
    rig.arrives(&Source {
        map: vec![(1, 14)],
        ..Source::new("C", 4)
    });
    let (into, speaker) = ends(RATE, 2);
    rig.cards.set_output(Some((into, 2)));

    let (held, is_held) = mpsc::channel::<()>();
    let (go_on, waits) = mpsc::channel::<()>();
    let cards = rig.cards.clone();
    let holder = std::thread::spawn(move || {
        cards.hold_every_lock(|| {
            held.send(()).expect("the test waits for it");
            // (Until told, or until the test has failed.)
            let _ = waits.recv();
        });
    });
    is_held.recv().expect("the locks are held");
    let (done, is_done) = mpsc::channel();
    let running = std::thread::spawn(move || {
        let mut asked_for = 0;
        for _ in 0..100 {
            let row = rig.row(0);
            asked_for += rig.block();
            assert_eq!(rig.planar[0], row, "the card's sound is whole");
        }
        let _ = done.send((rig, asked_for));
    });
    let in_time = is_done.recv_timeout(Duration::from_secs(20));
    let _ = go_on.send(());
    holder.join().expect("the holder");
    let (mut rig, asked_for) = in_time.expect("a hundred blocks while the locks are held");
    running.join().expect("the sound threads");
    assert_eq!(asked_for, 0);
    assert!(rig.heard(), "on the card it had");

    // Let go: the changes are taken.
    rig.speaker = speaker;
    let after = [
        Source::new("A", 2),
        Source::new("new", 12),
        Source {
            map: vec![(1, 14)],
            ..Source::new("C", 4)
        },
    ];
    for _ in 0..200 {
        for s in &after {
            rig.arrives(s);
        }
        assert_eq!(rig.block(), 0);
    }
    assert!(rig.heard(), "on the new card");
    let sounds = |i: usize| rig.planar[i].iter().any(|x| *x != 0.0);
    assert!(sounds(12), "the new source");
    assert!(sounds(14) && !sounds(4), "the source moved");
    assert!(!sounds(3), "the one that went");
}

/// The desk's thread ends and another is started: it goes on with the cards and the
/// sources there are, and they need not be opened or heard of anew.
#[test]
fn a_desk_started_again_plays_what_the_one_before_played() {
    let mut rig = Rig::new(noise);
    let sources = eight_sources();
    for b in 0..400 {
        if b == 200 {
            rig.desk = None;
            rig.desk = Some(rig.cards.desk_side());
        }
        for s in &sources {
            rig.arrives(s);
        }
        assert_eq!(rig.block(), 0, "block {b}");
    }
    assert!(rig.heard());
    for (i, input) in rig.planar.iter().take(10).enumerate() {
        assert!(input.iter().any(|x| *x != 0.0), "input {i}");
    }
}
