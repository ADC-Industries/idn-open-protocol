//! The switcher's sounds beside the program's: the monitor, the preview
//! output, each mix, each input recorded on its own and each track of a sound-track
//! recording. Each is a mix of its own ([`TimedMix`]) that reads the same rings the program
//! is made from, or the program's own sound, at its own places; it waits for its own sources
//! only, so that a slow one holds up nothing else.
//!
//! The sound thread has them all ([`AllMixes`]), made elsewhere and handed in with an
//! [`Ask`]. What each is made of is said by the frame clock ([`Told`]); when it is made is
//! the time's matter alone.

use super::last_stage::LastStage;
use super::timed_sound::{
    Figures, Given, MOST_VOICES, Order, Plan, Step, Tap, TimedMix, TimedSettings, Voice,
};
use idn_sound::last::Last;
use idn_sound::ring::Reader;
use idn_sound::time::{Clock, Ns, SampleNo};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

/// The program's own mix. The others' ids begin after it and are never used again.
pub(super) const PROGRAM: u64 = 0;

/// The most mixes beside the program's.
pub(super) const MOST_SIDES: usize = 64;

/// A plan that says nothing new is sent again after this long: one said on a clock the sound
/// thread had not taken up yet is lost.
const SAID_AGAIN: Duration = Duration::from_millis(500);

/// Whose sound a mix beside the program's is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Who {
    Monitor,
    Preview,
    /// A mix's output, by the mix's id.
    Mix(u32),
    /// The recordings of an input on its own, by the input's id.
    Iso(u32),
    /// Track `n` (0: the program's sound) of the `of` of a sound-track recording.
    Track {
        rec: u64,
        n: usize,
        of: usize,
    },
}

impl Who {
    /// Its name in the state.
    pub(super) fn name(&self) -> String {
        match self {
            Who::Monitor => "monitor".into(),
            Who::Preview => "preview".into(),
            Who::Mix(id) => format!("mix {id}"),
            Who::Iso(id) => format!("recording of input {id}"),
            Who::Track { rec, n, .. } => format!("recording {rec} track {}", n + 1),
        }
    }
}

/// A mix beside the program's as those who hand its sound on know it.
pub(super) struct SideOut {
    pub(super) id: u64,
    pub(super) who: Who,
    /// Its sound by its numbers.
    pub(super) sound: [Reader; 2],
    /// Sources of its that there was no voice for, in its last plan.
    pub(super) left_out: AtomicU64,
}

/// What is asked of the sound thread.
// (Held as they are: boxed, the sound thread would free the plans.)
#[allow(clippy::large_enum_variant)]
pub(super) enum Ask {
    /// Handed to the mix with this id.
    Do(u64, Order),
    /// One more mix.
    Open(u64, Box<TimedMix>),
    Close(u64),
    /// Every mix but the program's closed.
    CloseAll,
}

/// What the sound thread is done with.
#[allow(clippy::large_enum_variant)]
pub(super) enum Gone {
    // (Only ever dropped.)
    Order(#[allow(dead_code)] Order),
    Mix(#[allow(dead_code)] Box<TimedMix>),
}

struct Side {
    id: u64,
    mix: Box<TimedMix>,
    /// What was made and is not handed on yet.
    have: Option<Given>,
}

/// Every mix the sound thread makes. Takes no memory after it is made.
pub(super) struct AllMixes {
    program: TimedMix,
    sides: Vec<Side>,
    /// How many samples of a mix beside the program's are handed on at a time.
    at_once: usize,
    gone: Vec<Gone>,
}

impl AllMixes {
    pub(super) fn new(program: TimedMix, at_once: usize) -> AllMixes {
        AllMixes {
            program,
            sides: Vec::with_capacity(MOST_SIDES),
            at_once: at_once.max(1),
            gone: Vec::with_capacity(4 * MOST_SIDES),
        }
    }

    /// Something asked.
    pub(super) fn ask(&mut self, ask: Ask) {
        match ask {
            Ask::Do(PROGRAM, order) => self.program.order(order),
            Ask::Do(id, order) => match self.sides.iter_mut().find(|s| s.id == id) {
                Some(s) => s.mix.order(order),
                None => self.gone.push(Gone::Order(order)),
            },
            Ask::Open(id, mix) if self.sides.len() < self.sides.capacity() => {
                self.sides.push(Side {
                    id,
                    mix,
                    have: None,
                });
            }
            // (Out of all proportion: handed back unheard.)
            Ask::Open(_, mix) => self.gone.push(Gone::Mix(mix)),
            Ask::Close(id) => {
                if let Some(i) = self.sides.iter().position(|s| s.id == id) {
                    self.gone.push(Gone::Mix(self.sides.swap_remove(i).mix));
                }
            }
            Ask::CloseAll => {
                while let Some(s) = self.sides.pop() {
                    self.gone.push(Gone::Mix(s.mix));
                }
            }
        }
    }

    /// Something no longer used, to be let go where memory may be freed.
    pub(super) fn take_gone(&mut self) -> Option<Gone> {
        self.gone.pop().or_else(|| {
            let mut sides = self.sides.iter_mut();
            self.program
                .take_gone()
                .or_else(|| sides.find_map(|s| s.mix.take_gone()))
                .map(Gone::Order)
        })
    }

    /// [`take_gone`](Self::take_gone)'s back: there was no place for it.
    pub(super) fn put_gone(&mut self, gone: Gone) {
        self.gone.push(gone);
    }

    /// Everything whose time has come at `now`, read from `clock`: the program's first, so
    /// that who reads it finds it. `given` is told of each stretch with its mix's id. Gives
    /// how long there is nothing to do then, in nanoseconds.
    pub(super) fn step(&mut self, now: Ns, clock: Clock, mut given: impl FnMut(u64, Given)) -> i64 {
        let mut wait = loop {
            match self.program.step(now, clock) {
                Step::Given(g) => given(PROGRAM, g),
                Step::Again => {}
                Step::Wait(ns) => break ns,
            }
        };
        for side in &mut self.sides {
            let ns = loop {
                match side.mix.step(now, clock) {
                    Step::Given(g) => {
                        if !side.have.as_mut().is_some_and(|h| h.join(&g))
                            && let Some(before) = side.have.replace(g)
                        {
                            // (The numbering began anew.)
                            given(side.id, before);
                        }
                        if let Some(ready) = side.have.take_if(|h| h.len >= self.at_once) {
                            given(side.id, ready);
                        }
                    }
                    Step::Again => {}
                    Step::Wait(ns) => break ns,
                }
            };
            wait = wait.min(ns);
        }
        wait
    }

    /// How the program's sound is going.
    pub(super) fn figures(&self) -> Figures {
        self.program.figures()
    }

    /// How the others' is, by their ids, into `to` (which has room for [`MOST_SIDES`]).
    pub(super) fn side_figures(&self, to: &mut Vec<(u64, Figures)>) {
        to.clear();
        let all = self.sides.iter().map(|s| (s.id, s.mix.figures()));
        to.extend(all.take(to.capacity()));
    }
}

/// A sound to be heard: where it is read, how long after it was taken it is placed, in
/// samples, and its level.
#[derive(Clone)]
pub(super) struct Placed {
    pub(super) tap: Arc<Tap>,
    pub(super) delay: i64,
    pub(super) level: f32,
}

/// A voice a mix has.
struct Known {
    id: u64,
    tap: Arc<Tap>,
    delay: i64,
    /// The plan that is being made names it.
    named: bool,
}

/// What it takes to hand something to the mixes.
pub(super) struct Hand<'a> {
    pub(super) orders: &'a SyncSender<Ask>,
    /// The next voice's name.
    pub(super) ids: &'a AtomicU64,
    pub(super) rate: u32,
    pub(super) settings: &'a TimedSettings,
}

impl Hand<'_> {
    /// False when there was no place for it.
    pub(super) fn ask(&self, ask: Ask) -> bool {
        self.orders.try_send(ask).is_ok()
    }
}

/// What one mix has been told.
pub(super) struct Told {
    /// Its id.
    to: u64,
    known: Vec<Known>,
    /// The last plan, and when.
    sent: Option<(Plan, Instant)>,
    /// The last stage it was given (`None`: nothing said yet).
    last: Option<Option<LastStage>>,
    /// How many sources there was no voice for in the last plan.
    left_out: usize,
}

impl Told {
    pub(super) fn new(to: u64) -> Told {
        Told {
            to,
            known: Vec::new(),
            sent: None,
            last: None,
            left_out: 0,
        }
    }

    pub(super) fn to(&self) -> u64 {
        self.to
    }

    /// Where the sounds it hears are read, each with its delay.
    pub(super) fn hears(&self) -> impl Iterator<Item = (&Tap, i64)> {
        self.known.iter().map(|k| (&*k.tap, k.delay))
    }

    /// Its sound ends in `last` from here on (none: in no last stage).
    pub(super) fn end_in(&mut self, by: &Hand<'_>, last: Option<LastStage>) {
        let last = last.filter(|l| l.on);
        if self.last == Some(last) {
            return;
        }
        let made = last.map(|l| Box::new(Last::new(by.rate, 2, l.settings())));
        if by.ask(Ask::Do(self.to, Order::Last(made))) {
            self.last = Some(last);
        }
    }

    /// `plan` with `heard` as its voices, at the time `here`: those the mix hasn't got are
    /// handed to it first. A plan that says the same as the last isn't sent.
    ///
    /// Where there are more than [`MOST_VOICES`]: those the mix has already stay, and what
    /// places are left go to the others in the order of `heard`. So the sources that sound go
    /// on, and nothing changes from frame to frame. Gives how many are left out, when that
    /// isn't what it was.
    pub(super) fn tell(
        &mut self,
        by: &Hand<'_>,
        mut plan: Plan,
        heard: &[Placed],
        here: Instant,
    ) -> Option<usize> {
        let place = |known: &[Known], h: &Placed| {
            let is = |k: &Known| k.delay == h.delay && Arc::ptr_eq(&k.tap, &h.tap);
            known.iter().position(is)
        };
        for k in &mut self.known {
            k.named = false;
        }
        let there = heard.iter().filter(|h| place(&self.known, h).is_some());
        let mut free = MOST_VOICES.saturating_sub(there.count());
        let mut left_out = 0;
        for h in heard {
            let at = match place(&self.known, h) {
                Some(at) => at,
                None if free == 0 => {
                    left_out += 1;
                    continue;
                }
                None => {
                    let id = by.ids.fetch_add(1, Ordering::Relaxed);
                    let v = Voice::new(id, h.tap.clone(), h.delay, by.rate, by.settings);
                    if !by.ask(Ask::Do(self.to, Order::Voice(v))) {
                        // (With the next frame.)
                        continue;
                    }
                    free -= 1;
                    self.known.push(Known {
                        id,
                        tap: h.tap.clone(),
                        delay: h.delay,
                        named: false,
                    });
                    self.known.len() - 1
                }
            };
            let k = &mut self.known[at];
            if plan.hear(k.id, h.level) {
                k.named = true;
            } else {
                left_out += 1;
            }
        }
        self.known.retain(|k| k.named);
        // (Whatever isn't named goes, an earlier run of the frame clock's too.)
        plan.newest = by.ids.load(Ordering::Relaxed).saturating_sub(1);
        let said = self.sent.as_ref().is_some_and(|(last, when)| {
            plan.says(last) && here.saturating_duration_since(*when) < SAID_AGAIN
        });
        if !said && by.ask(Ask::Do(self.to, Order::Plan(plan))) {
            self.sent = Some((plan, here));
        }
        let was = std::mem::replace(&mut self.left_out, left_out);
        (was != left_out).then_some(left_out)
    }
}

/// Where a sound is placed whose picture is `age` old now (`None`: not known): where it `was`
/// while that is no more than `near` off, as each move is a crossfade.
pub(super) fn steady(was: Option<i64>, age: Option<i64>, near: i64) -> Option<i64> {
    match (was, age) {
        (Some(was), Some(age)) if (age - was).abs() <= near => Some(was),
        (_, Some(age)) => Some(age),
        (was, None) => was,
    }
}

/// A recording's tracks brought together: each is made by a mix of its own, and what goes to
/// the recording is the stretch of numbers all of them have.
pub(super) struct Together {
    parts: Vec<Option<Given>>,
    /// More than this is not kept of a track the others don't come up with, in samples.
    most: usize,
}

impl Together {
    pub(super) fn new(tracks: usize, most: usize) -> Together {
        Together {
            parts: vec![None; tracks],
            most: most.max(1),
        }
    }

    /// More of track `n`.
    pub(super) fn add(&mut self, n: usize, g: Given) {
        let Some(part) = self.parts.get_mut(n) else {
            return;
        };
        if !part.as_mut().is_some_and(|h| h.join(&g)) {
            // (Its numbering began anew: what waited is of before.)
            *part = Some(g);
        }
        if let Some(h) = part {
            let from = end_of(h) - self.most as i64;
            cut(h, from);
        }
    }

    /// The next stretch that every track has.
    pub(super) fn ready(&mut self) -> Option<Given> {
        let first = (*self.parts.first()?)?.account;
        let (mut from, mut to, mut added) = (first.first, i64::MAX, 0);
        for part in &self.parts {
            let g = part.as_ref()?;
            let a = g.account;
            if a.clock != first.clock || a.rate != first.rate {
                return None;
            }
            (from, to) = (from.max(a.first), to.min(end_of(g)));
            added = added.max(a.added_ns);
        }
        if to <= from {
            return None;
        }
        for part in &mut self.parts {
            if let Some(g) = part {
                cut(g, to);
                if g.len == 0 {
                    *part = None;
                }
            }
        }
        let mut account = first;
        (account.first, account.added_ns) = (from, added);
        Some(Given {
            account,
            len: (to - from) as usize,
        })
    }
}

/// The place after a stretch's last sample.
fn end_of(g: &Given) -> SampleNo {
    g.account.first + g.len as i64
}

/// Lets go of what of `g` lies before `from`.
fn cut(g: &mut Given, from: SampleNo) {
    let n = (from - g.account.first).clamp(0, g.len as i64) as usize;
    g.account = g.account.skip(n);
    g.len -= n;
}

#[cfg(test)]
mod tests {
    use super::super::timed_sound::tests::{HERE, N0, RATE, SECOND, Source, T0, saw};
    use super::*;
    use idn_sound::time::{Account, length_ns, start_of};
    use std::collections::BTreeMap;
    use std::sync::mpsc::{Receiver, sync_channel};

    /// What was given of one mix: its stretches, each with when, and its left side.
    #[derive(Default)]
    struct Heard {
        given: Vec<(Ns, Given)>,
        sound: Vec<f32>,
    }

    impl Heard {
        fn first(&self) -> SampleNo {
            self.given[0].1.account.first
        }

        /// Every stretch goes on where the one before ended. Gives the place after the last.
        fn end(&self) -> SampleNo {
            let mut next = self.first();
            for (_, g) in &self.given {
                assert_eq!(g.account.first, next, "a hole or a repeat in the numbers");
                next += g.len as i64;
            }
            next
        }

        fn at(&self, place: SampleNo) -> f32 {
            self.sound[(place - self.first()) as usize]
        }

        /// How many samples were given from `from` to `to`, ms after the start.
        fn during(&self, from: Ns, to: Ns) -> usize {
            let ms = |ms| T0 + ms * 1_000_000;
            let there = |t: &Ns| (ms(from)..ms(to)).contains(t);
            let given = self.given.iter().filter(|(t, _)| there(t));
            given.map(|(_, g)| g.len).sum()
        }
    }

    /// The sound thread's part and the frame clock's, on time given by hand.
    struct Rig {
        all: AllMixes,
        orders: SyncSender<Ask>,
        orders_rx: Receiver<Ask>,
        ids: AtomicU64,
        settings: TimedSettings,
        sound: BTreeMap<u64, [Reader; 2]>,
        told: BTreeMap<u64, Told>,
        program: Arc<Tap>,
        heard: BTreeMap<u64, Heard>,
        began: Instant,
        now: Ns,
    }

    impl Rig {
        fn new() -> Rig {
            let settings = TimedSettings::default();
            let (mix, sound) = TimedMix::new(RATE, settings);
            let (orders, orders_rx) = sync_channel(256);
            Rig {
                program: mix.tap(),
                all: AllMixes::new(mix, 480),
                orders,
                orders_rx,
                ids: AtomicU64::new(1),
                settings,
                sound: BTreeMap::from([(PROGRAM, sound)]),
                told: BTreeMap::from([(PROGRAM, Told::new(PROGRAM))]),
                heard: BTreeMap::new(),
                began: Instant::now(),
                now: T0,
            }
        }

        fn open(&mut self, id: u64) {
            let (mix, sound) = TimedMix::new(RATE, self.settings);
            self.sound.insert(id, sound);
            self.told.insert(id, Told::new(id));
            assert!(self.orders.try_send(Ask::Open(id, Box::new(mix))).is_ok());
        }

        /// What the frame clock says of mix `id` for the frame due `ms` after the start. How
        /// many sources were left out, where that is another number than before.
        fn tell(
            &mut self,
            id: u64,
            ms: i64,
            last: Option<LastStage>,
            heard: &[Placed],
        ) -> Option<usize> {
            let by = Hand {
                orders: &self.orders,
                ids: &self.ids,
                rate: RATE,
                settings: &self.settings,
            };
            let told = self.told.get_mut(&id).unwrap();
            told.end_in(&by, last);
            let plan = Plan {
                fade: 480,
                ..Plan::silent(N0 + ms * 48, HERE)
            };
            let here = self.began + Duration::from_millis(ms as u64);
            told.tell(&by, plan, heard, here)
        }

        /// Time goes on to `ms` after the start, half a millisecond at a time.
        fn run(&mut self, ms: i64, sources: &mut [&mut Source]) {
            while self.now < T0 + Ns::from(ms) * 1_000_000 {
                self.now += 500_000;
                for s in sources.iter_mut() {
                    s.until(self.now);
                }
                while let Ok(ask) = self.orders_rx.try_recv() {
                    self.all.ask(ask);
                }
                let (sound, heard, now) = (&self.sound, &mut self.heard, self.now);
                let wait = self.all.step(now, HERE, |id, g| {
                    let mut x = vec![0.0; g.len];
                    assert!(sound[&id][0].read(g.account.first, &mut x).whole());
                    let h = heard.entry(id).or_default();
                    h.sound.extend(x);
                    h.given.push((now, g));
                });
                assert!(wait > 0);
            }
        }
    }

    fn placed(tap: Arc<Tap>, delay: i64) -> Placed {
        Placed {
            tap,
            delay,
            level: 1.0,
        }
    }

    fn quiet(n: SampleNo) -> f32 {
        saw(n) * 0.5
    }

    /// A loud tone, 6 dB over full scale.
    fn loud(n: SampleNo) -> f32 {
        ((n.rem_euclid(48_000)) as f32 * 0.13).sin() * 2.0
    }

    /// The pictures are held up for half a second and nothing is said meanwhile: the
    /// monitor on the program, the preview, a mix with a feed of its own, an input's own
    /// recording and both tracks of a sound-track recording go on, each sample the one
    /// after the last at its own place, as many while they are held up as at any time.
    #[test]
    fn every_listener_goes_on_while_the_pictures_are_held_up() {
        const MONITOR: u64 = 1;
        // (The preview, the feed, the recording, and the recording's track of the input.)
        const INPUTS: [(u64, i64); 4] = [(2, 1_600), (3, 0), (4, 2_000), (6, 1_600)];
        const TRACK: u64 = 5;
        let mut a = Source::new(256, 1_000_000, quiet);
        let mut c = Source::new(480, 12_000_000, quiet);
        let mut r = Rig::new();
        r.open(MONITOR);
        r.open(TRACK);
        for (id, _) in INPUTS {
            r.open(id);
        }
        r.run(50, &mut [&mut a, &mut c]);
        for frame in 0..90 {
            let ms = 50 + frame * 100 / 3;
            // Held up from one second to one and a half.
            if !(1_000..1_500).contains(&ms) {
                let last = Some(LastStage::default());
                let program = placed(r.program.clone(), 0);
                r.tell(PROGRAM, ms, last, &[placed(a.rx.tap(), 1_600)]);
                r.tell(MONITOR, ms, last, std::slice::from_ref(&program));
                r.tell(TRACK, ms, None, &[program]);
                for (id, delay) in INPUTS {
                    r.tell(id, ms, None, &[placed(c.rx.tap(), delay)]);
                }
            }
            r.run(ms + 33, &mut [&mut a, &mut c]);
        }
        // (From after the first plan's crossfades.)
        let from = N0 + 100 * 48;
        let expect = |id: u64, delay: i64| {
            let h = &r.heard[&id];
            let end = h.end();
            assert!(end - from > 2 * i64::from(RATE), "over two seconds of {id}");
            for place in from..end {
                assert_eq!(h.at(place), quiet(place - delay), "{id}: {}", place - N0);
            }
            let while_held = h.during(1_000, 1_500);
            assert!((23_000..25_000).contains(&while_held), "{id}: {while_held}");
        };
        expect(PROGRAM, 1_600);
        expect(MONITOR, 1_600);
        expect(TRACK, 1_600);
        for (id, delay) in INPUTS {
            expect(id, delay);
        }
        // The slow input held up its own listeners, and nobody else.
        let mut sides = Vec::with_capacity(MOST_SIDES);
        r.all.side_figures(&mut sides);
        assert!(sides.iter().all(|s| s.1.missing == 0), "{sides:?}");
        let decide = TimedSettings::default().decide_ns;
        assert_eq!(r.all.figures().wait_ns, decide);
    }

    /// A stretch names the place of its first sample; what is said to have been added is
    /// what passed until it was there, for a mix that reads the program's sound too.
    #[test]
    fn a_listeners_account_is_when_its_sound_is_there() {
        let mut a = Source::new(256, 1_000_000, quiet);
        let mut r = Rig::new();
        r.open(1);
        r.run(50, &mut [&mut a]);
        let program = placed(r.program.clone(), 0);
        let last = Some(LastStage::default());
        r.tell(PROGRAM, 50, last, &[placed(a.rx.tap(), 1_000)]);
        r.tell(1, 50, None, &[program]);
        r.run(500, &mut [&mut a]);
        for id in [PROGRAM, 1] {
            let h = &r.heard[&id];
            h.end();
            for (now, g) in h.given.iter().skip(20) {
                assert_eq!((g.account.rate, g.account.clock), (RATE, HERE));
                // (Looked at each half millisecond.)
                let after = now - g.account.earliest();
                assert!((-2..=500_000).contains(&after), "{id}: {after}");
            }
        }
    }

    /// No sample of a sound that is far over full scale leaves above the ceiling, and it is
    /// counted; the stage's look-ahead is in what is said to be added, and in the parts of
    /// the delay as processing.
    #[test]
    fn nothing_leaves_above_the_ceiling() {
        let mut a = Source::new(256, 1_000_000, loud);
        let mut r = Rig::new();
        r.run(50, &mut [&mut a]);
        r.tell(PROGRAM, 50, None, &[placed(a.rx.tap(), 1_000)]);
        r.run(300, &mut [&mut a]);
        let before = r.heard[&PROGRAM].given.last().unwrap().1.account.added_ns;
        assert!(r.heard[&PROGRAM].sound.iter().any(|x| x.abs() > 1.9));
        let from = r.heard[&PROGRAM].end();
        r.tell(
            PROGRAM,
            300,
            Some(LastStage::default()),
            &[placed(a.rx.tap(), 1_000)],
        );
        r.run(1_000, &mut [&mut a]);
        let h = &r.heard[&PROGRAM];
        let end = h.end();
        assert!(end - from > 30_000);
        let ceiling = 10f32.powf(-1.0 / 20.0) + 1e-5;
        for place in from..end {
            assert!(h.at(place).abs() <= ceiling, "{}", h.at(place));
        }
        // It is the ceiling it is held to, not silence.
        assert!((from..end).any(|p| h.at(p).abs() > 0.8));
        let f = r.all.figures();
        assert!(f.last.limited > 0 && f.last.most_db > 5.0, "{:?}", f.last);
        assert_eq!((f.last.cut, f.last_late), (0, 48));
        let part = f.wanted.part(idn_sound::delay::Part::Processing);
        assert_eq!(part, 1_000_000);
        let after = h.given.last().unwrap().1.account.added_ns;
        assert!(after.abs_diff(before + 1_000_000) <= 2, "{before}, {after}");
    }

    /// The last stage comes on, is changed for one that looks further ahead, for one that
    /// looks less far, and goes: sound that needs nothing of it is the same to the last
    /// sample throughout, none left out and none given twice.
    #[test]
    fn another_last_stage_leaves_no_hole() {
        let mut a = Source::new(256, 1_000_000, quiet);
        let mut r = Rig::new();
        r.run(50, &mut [&mut a]);
        let stage = |look_ahead_ms| {
            Some(LastStage {
                look_ahead_ms,
                ..LastStage::default()
            })
        };
        let off = Some(LastStage {
            on: false,
            ..LastStage::default()
        });
        let all = [None, stage(1.0), stage(10.0), stage(2.0), off, stage(0.0)];
        for (k, last) in all.into_iter().enumerate() {
            let ms = 50 + k as i64 * 100;
            r.tell(PROGRAM, ms, last, &[placed(a.rx.tap(), 1_000)]);
            r.run(ms + 100, &mut [&mut a]);
            let late = r.all.figures().last_late;
            assert_eq!(late, [0, 48, 480, 96, 0, 0][k]);
        }
        let h = &r.heard[&PROGRAM];
        for place in N0 + 100 * 48..h.end() {
            assert_eq!(h.at(place), quiet(place - 1_000), "{}", place - N0);
        }
        // Each one that was done with came back.
        let mut back = 0;
        while let Some(gone) = r.all.take_gone() {
            back += usize::from(matches!(gone, Gone::Order(Order::Last(Some(_)))));
        }
        assert_eq!(back, 3);
    }

    /// The monitor goes from the program to an input on its own and back: the numbers go
    /// on, what is heard is the one, then the other, and no step is larger than an even
    /// crossfade's.
    #[test]
    fn solo_comes_and_goes_without_a_break() {
        let mut a = Source::new(256, 1_000_000, |_| 0.5);
        let mut c = Source::new(480, 12_000_000, |_| -0.5);
        let mut r = Rig::new();
        r.open(1);
        r.run(100, &mut [&mut a, &mut c]);
        r.tell(PROGRAM, 100, None, &[placed(a.rx.tap(), 1_600)]);
        let program = [placed(r.program.clone(), 0)];
        r.tell(1, 100, None, &program);
        r.run(400, &mut [&mut a, &mut c]);
        r.tell(1, 410, None, &[placed(c.rx.tap(), 0)]);
        r.run(700, &mut [&mut a, &mut c]);
        r.tell(1, 710, None, &program);
        r.run(1_000, &mut [&mut a, &mut c]);
        let h = &r.heard[&1];
        let end = h.end();
        for (ms, want) in [(200, 0.5), (405, 0.5), (500, -0.5), (800, 0.5)] {
            let x = h.at(N0 + ms * 48);
            assert!((x - want).abs() < 1e-6, "{ms} ms: {x}");
        }
        let most = 1.0 / 480.0 + 1e-5;
        for place in N0 + 200 * 48..end {
            let step = (h.at(place) - h.at(place - 1)).abs();
            assert!(step <= most, "{step} at {}", place - N0);
        }
    }

    /// More sources than a mix has voices for: those that sound stay, whatever comes before
    /// them in the list; the rest are left out, counted once, and no voice is made for them
    /// frame after frame. As places get free, the next in the list come in.
    #[test]
    fn more_sources_than_voices_are_left_out_by_a_stable_rule() {
        let mut a = Source::new(256, 1_000_000, quiet);
        let mut r = Rig::new();
        r.run(50, &mut [&mut a]);
        // (One source at many places.)
        let of = |delays: std::ops::Range<i64>| -> Vec<Placed> {
            delays.map(|d| placed(a.rx.tap(), 1_000 + d)).collect()
        };
        let all = MOST_VOICES as i64;
        let has = |r: &Rig| -> Vec<i64> { r.told[&PROGRAM].hears().map(|h| h.1 - 1_000).collect() };
        let mut heard = of(10..all);
        assert_eq!(r.tell(PROGRAM, 50, None, &heard), None);
        // Fifteen more, put before those that sound: ten find a place.
        heard = [of(100..115), heard].concat();
        assert_eq!(r.tell(PROGRAM, 83, None, &heard), Some(5));
        let want: Vec<i64> = (10..all).chain(100..110).collect();
        assert_eq!(has(&r), want);
        let made = r.ids.load(Ordering::Relaxed);
        assert_eq!(r.tell(PROGRAM, 116, None, &heard), None, "said once");
        assert_eq!(r.ids.load(Ordering::Relaxed), made, "no voice made anew");
        assert_eq!(has(&r), want);
        // Three that sounded go.
        heard.truncate(heard.len() - 3);
        assert_eq!(r.tell(PROGRAM, 150, None, &heard), Some(2));
        let want: Vec<i64> = (10..all - 3).chain(100..113).collect();
        assert_eq!(has(&r), want);
        assert_eq!(r.tell(PROGRAM, 183, None, &of(10..all)), Some(0));
    }

    /// More mixes than there is room for are handed back, as one that is closed is; asked
    /// again of one that is gone, nothing happens.
    #[test]
    fn mixes_come_and_go_within_bounds() {
        let settings = TimedSettings {
            kept_ns: 1_000_000,
            ..TimedSettings::default()
        };
        let new = || TimedMix::new(RATE, settings).0;
        let mut all = AllMixes::new(new(), 480);
        let room = all.sides.capacity();
        for id in 1..=room as u64 + 1 {
            all.ask(Ask::Open(id, Box::new(new())));
        }
        assert_eq!(all.sides.len(), room);
        assert!(matches!(all.take_gone(), Some(Gone::Mix(_))));
        assert!(all.take_gone().is_none());
        all.ask(Ask::Close(3));
        all.ask(Ask::Close(3));
        assert!(matches!(all.take_gone(), Some(Gone::Mix(_))));
        assert!(all.take_gone().is_none());
        all.ask(Ask::Do(3, Order::Plan(Plan::silent(N0, HERE))));
        assert!(matches!(all.take_gone(), Some(Gone::Order(_))));
        all.ask(Ask::CloseAll);
        assert!(all.sides.is_empty());
        assert_eq!(all.sides.capacity(), room);
    }

    fn given(first: SampleNo, len: usize, added_ns: u32) -> Given {
        Given {
            account: Account::taken(first, RATE, HERE).after(added_ns),
            len,
        }
    }

    /// Tracks that begin and come unlike go to the recording as one: only numbers all have,
    /// each once, with the most that was added to any.
    #[test]
    fn a_recordings_tracks_go_together() {
        let mut t = Together::new(3, 48_000);
        t.add(0, given(1_000, 480, 10));
        assert_eq!(t.ready(), None, "the others have nothing yet");
        t.add(1, given(1_100, 480, 30));
        t.add(2, given(900, 320, 20));
        assert_eq!(t.ready(), Some(given(1_100, 120, 30)));
        assert_eq!(t.ready(), None);
        t.add(2, given(1_220, 480, 20));
        let next = t.ready().unwrap();
        assert_eq!((next.account.first, next.len), (1_220, 260));
        // One track's numbering begins anew on another clock: nothing until all are there.
        let other = |mut g: Given| {
            g.account.clock = Clock::Site(8);
            g
        };
        t.add(0, other(given(5_000, 480, 0)));
        assert_eq!(t.ready(), None);
        t.add(1, other(given(5_010, 480, 0)));
        t.add(2, other(given(5_000, 480, 0)));
        let next = t.ready().unwrap();
        assert_eq!((next.account.first, next.len), (5_010, 470));
    }

    /// Of a track the others don't come up with only so much is kept, its newest.
    #[test]
    fn a_track_alone_does_not_pile_up() {
        let mut t = Together::new(2, 1_000);
        for k in 0..10 {
            t.add(0, given(k * 480, 480, 0));
        }
        t.add(1, given(0, 4_800, 0));
        let got = t.ready().unwrap();
        assert_eq!((got.account.first, got.len), (3_800, 1_000));
    }

    /// Where a sound is placed stays while its picture's age only jitters.
    #[test]
    fn a_place_moves_only_with_a_real_change() {
        assert_eq!(steady(None, None, 240), None);
        assert_eq!(steady(None, Some(1_600), 240), Some(1_600));
        assert_eq!(steady(Some(1_600), Some(1_840), 240), Some(1_600));
        assert_eq!(steady(Some(1_600), Some(1_841), 240), Some(1_841));
        assert_eq!(steady(Some(1_600), None, 240), Some(1_600));
    }

    /// The program's sound on another's place: the wait of who reads it covers the
    /// program's own, its block and its last stage, whichever way the blocks fall.
    #[test]
    fn who_reads_the_program_waits_for_it() {
        let mut a = Source::new(256, 1_000_000, quiet);
        let mut r = Rig::new();
        // (The listener's blocks begin elsewhere than the program's.)
        r.run(7, &mut [&mut a]);
        r.open(1);
        let last = Some(LastStage::default());
        let program = placed(r.program.clone(), 0);
        r.tell(PROGRAM, 50, last, &[placed(a.rx.tap(), 1_000)]);
        r.tell(1, 50, None, &[program]);
        r.run(600, &mut [&mut a]);
        let mut sides = Vec::with_capacity(MOST_SIDES);
        r.all.side_figures(&mut sides);
        assert_eq!(sides[0].1.missing, 0);
        let more = sides[0].1.wait_ns - r.all.figures().wait_ns;
        let safety = r.settings.safety.least_ns;
        let want = length_ns(64, RATE) + 1_000_000 + safety;
        assert!((more - want).abs() <= 2, "{more}, {want}");
        let h = &r.heard[&1];
        for place in N0 + 100 * 48..h.end() {
            assert_eq!(h.at(place), r.heard[&PROGRAM].at(place));
        }
        assert!(start_of(h.end(), RATE) > T0 + SECOND / 2);
    }
}
