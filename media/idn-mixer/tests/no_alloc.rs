//! Changing the running desk takes no memory on the thread that runs its blocks and gives
//! none back there: that thread may otherwise wait for one that holds the system's memory,
//! and a block comes late.
//!
//! Each change is asked, made and handed over as the engine does it: what the desk needs is
//! noted by the desk's thread, made off it, taken in between two blocks, and what was
//! replaced freed off it. What the desk's thread does of that, and the blocks after, are run
//! with every allocation, release and move of memory on this thread counted. The count must
//! be none.

use idn_mixer::desk::{
    BLOCK, DenoiseKind, Desk, Inserts, Later, LearnRoom, LearnStrip, MAIN_CHAIN, Needed,
    NoisePrint, OUTPUTS, Prepared, Rings, Room, STREAM_STRIP, Seen, Settings, Timeline,
    channel_chain, inputs_marked,
};
use idn_mixer::fx::EffectKind;
use idn_plugin_host::protocol::ChainAudio;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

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

/// How often `run` asked for memory, gave some back or had some moved.
fn asked(run: impl FnOnce()) -> u64 {
    COUNT.with(|n| n.set(0));
    COUNTING.with(|on| on.set(true));
    run();
    COUNTING.with(|on| on.set(false));
    COUNT.with(Cell::get)
}

const CHANNELS: usize = 4;
/// Blocks played after each change.
const BLOCKS: usize = 40;

/// A desk that plays, with the sound for its blocks.
struct Playing {
    d: Desk,
    input: Vec<Vec<f32>>,
    out: Vec<Vec<f32>>,
}

impl Playing {
    fn new() -> Playing {
        Playing::at(48_000)
    }

    /// One at `hz`, on this thread made ready as the engine's is before its first block.
    fn at(hz: u32) -> Playing {
        idn_dsp::denoise::ready_this_thread();
        let mut d = Desk::with_block_rate(CHANNELS, CHANNELS, OUTPUTS, BLOCK, hz);
        d.last_stage_runs(true);
        let block = d.block();
        let mut z = 1u32;
        let mut noise = || {
            z = z.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (z >> 8) as f32 / (1u32 << 24) as f32 * 0.6 - 0.3
        };
        let mut p = Playing {
            d,
            input: (0..CHANNELS)
                .map(|_| (0..block).map(|_| noise()).collect())
                .collect(),
            out: vec![vec![0.0; block]; OUTPUTS],
        };
        p.play(BLOCKS);
        p
    }

    fn play(&mut self, blocks: usize) {
        for _ in 0..blocks {
            self.d.process(&self.input, &mut self.out);
        }
    }

    /// `change` made on what is said of the settings, in force from sample `at`, and
    /// `blocks` played after it: how often the desk's thread asked for memory.
    fn change(&mut self, at: Option<i64>, blocks: usize, change: impl Fn(&mut Settings)) -> u64 {
        let (n, outputs) = self.d.shape();
        let mut s = (*self.d.said().settings()).clone();
        change(&mut s);
        let s = Arc::new(s.normalised(n, outputs));
        let mut needed = Needed::with_room(&s, outputs);
        let mut n = asked(|| self.d.needed_into(&s, &mut needed));
        let made = Prepared::make(&s, self.d.rate_hz(), needed);
        let (mut room, mut old, shared) = (Room::default(), None, s.clone());
        n += asked(|| {
            old = self.d.set_shared_at(at, shared, false, made, &mut room);
            self.play(blocks);
        });
        drop((old, room));
        n
    }
}

/// A change of every kind of setting that has to do with memory.
type Change = (&'static str, fn(&mut Settings));

const CHANGES: [Change; 12] = [
    ("levels and filters", |s| {
        let c = &mut s.channels[0];
        (c.fader, c.pan, c.hpf, c.hpf_slope) = (-6.0, 0.4, 120.0, 24);
        (c.lpf, c.eq_on, c.eq[1].on, c.eq[1].gain) = (9_000.0, true, true, 5.0);
        (c.gate.on, c.comp.on, c.limiter.on, c.deesser.on) = (true, true, true, true);
        s.main.geq.on = true;
        s.main.geq.gains[4] = 6.0;
        s.automix = true;
        s.channels[1].automix = true;
    }),
    ("longer delays", |s| {
        s.channels[1].delay = 200.0;
        s.channels[2].delay = 90.0;
        s.output_delay[0] = 340.0;
        s.output_delay[5] = 60.0;
    }),
    ("noise suppression", |s| {
        s.channels[0].denoise = true;
        s.stream.denoise = true;
        s.main.denoise = true;
        s.main.denoise_kind = DenoiseKind::LowDelay;
    }),
    ("the other kind of it", |s| {
        s.channels[0].denoise_kind = DenoiseKind::LowDelay;
        s.stream.denoise_kind = DenoiseKind::LowDelay;
        s.main.denoise = false;
    }),
    ("a linked pair", |s| s.channels[0].link = true),
    ("effects", |s| {
        s.channels[2].fx_sends[0].on = true;
        s.fx[0].effect.kind = EffectKind::Reverb;
        s.fx[1].effect.kind = EffectKind::Delay;
    }),
    ("other effects", |s| {
        s.fx[0].effect.kind = EffectKind::Chorus;
        s.fx[1].effect.kind = EffectKind::None;
    }),
    ("the last stage's ceiling", |s| s.last_stage.ceiling = -3.0),
    ("the output patch", |s| {
        s.outputs[2] = "post:1".into();
        s.outputs[3] = String::new();
        s.outputs[4] = "in:2".into();
    }),
    ("the last stage off", |s| s.last_stage.on = false),
    ("the last stage on", |s| s.last_stage.on = true),
    ("the channels for the musicians' ears", |s| {
        s.channels[1].iem = true;
        s.channels[2].iem = true;
    }),
];

/// A change of every kind of setting while the desk plays, each in force at once: none takes
/// memory on the desk's thread, as it is taken in or in the blocks after.
#[test]
fn a_change_of_settings_takes_no_memory_on_the_desks_thread() {
    let mut p = Playing::new();
    for (what, change) in CHANGES {
        assert_eq!(p.change(None, BLOCKS, change), 0, "{what}");
    }
}

/// The speech network turned on where its sound is converted to its rate and back: the
/// conversions have their room from the start too.
#[test]
fn noise_suppression_takes_no_memory_at_other_rates() {
    for hz in [44_100, 96_000] {
        let mut p = Playing::at(hz);
        let on = |s: &mut Settings| (s.channels[0].denoise, s.stream.denoise) = (true, true);
        assert_eq!(p.change(None, 4 * BLOCKS, on), 0, "at {hz} Hz");
    }
}

/// The same with each change waiting for a sample inside a later block, and with several
/// waiting at once that undo each other: what the first takes, the next has its own of.
#[test]
fn a_change_that_waits_takes_no_memory_when_its_sample_comes() {
    let mut p = Playing::new();
    for (what, change) in CHANGES {
        let at = p.d.next_sample() + 300;
        assert_eq!(p.change(Some(at), BLOCKS, change), 0, "{what}");
    }
    let first = p.d.next_sample();
    let turns: [Change; 4] = [
        ("one way", |s| {
            s.fx[0].effect.kind = EffectKind::Reverb;
            s.last_stage.ceiling = -1.0;
            s.outputs[2] = "bus:0".into();
        }),
        ("and back", |s| {
            s.fx[0].effect.kind = EffectKind::Chorus;
            s.last_stage.ceiling = -3.0;
            s.outputs[2] = "post:1".into();
        }),
        ("again", |s| {
            s.fx[0].effect.kind = EffectKind::Reverb;
            s.last_stage.ceiling = -1.0;
            s.channels[3].delay = 240.0;
        }),
        ("a last one", |s| s.fx[0].effect.kind = EffectKind::Chorus),
    ];
    for (k, (what, change)) in turns.into_iter().enumerate() {
        let at = first + 200 * (k as i64 + 1);
        assert_eq!(p.change(Some(at), 0, change), 0, "{what}");
    }
    assert_eq!(asked(|| p.play(BLOCKS)), 0, "as they take effect");
    // (What they replaced goes with the next change.)
    assert_eq!(p.change(None, BLOCKS, |s| s.main.fader = -2.0), 0);
}

/// A change at once while others wait, those given again after it with it in them: none takes
/// memory, as it is taken in, in the blocks up to them, or where the first of them went by on
/// the way.
#[test]
fn a_change_before_those_that_wait_takes_no_memory() {
    for late in [0, 5] {
        let mut p = Playing::new();
        let first = p.d.next_sample();
        let kind = |k: EffectKind| move |s: &mut Settings| s.fx[0].effect.kind = k;
        assert_eq!(p.change(Some(first + 300), 0, kind(EffectKind::Reverb)), 0);
        assert_eq!(p.change(Some(first + 900), 0, kind(EffectKind::Chorus)), 0);
        let mut timeline = Timeline::default();
        assert_eq!(asked(|| p.d.timeline_into(&mut timeline)), 0);
        let new = |s: &Settings| {
            let mut s = s.clone();
            s.outputs[2] = "post:1".into();
            s.channels[1].delay = 120.0;
            Arc::new(s.normalised(CHANNELS, OUTPUTS))
        };
        let made = |s: &Settings| Prepared::make(s, p.d.rate_hz(), p.d.needed(s));
        let mut room = Room::default();
        for l in &timeline.waiting {
            let s = new(&l.s);
            let made = made(&s);
            room.then(Later { s, ..l.clone() }, made);
        }
        let own = new(timeline.now.as_ref().expect("told"));
        let (own_made, shared) = (made(&own), own.clone());
        drop(timeline);
        let mut old = None;
        let n = asked(|| {
            p.play(late);
            old = p.d.set_shared_at(None, shared, false, own_made, &mut room);
            p.play(BLOCKS);
        });
        assert_eq!(n, 0, "{late} blocks late");
        assert!(old.is_some());
        assert_eq!(p.d.settings().fx[0].effect.kind, EffectKind::Chorus);
        drop((old, room, own));
        assert_eq!(p.change(None, BLOCKS, |s| s.main.fader = -2.0), 0);
    }
}

/// A room learned and kept: started and stopped without memory taken, its print made off
/// the desk's thread; an equal print from elsewhere takes its place, and none is freed.
#[test]
fn learning_a_room_takes_no_memory_on_the_desks_thread() {
    let mut p = Playing::new();
    let on = |s: &mut Settings| {
        (s.stream.denoise, s.stream.denoise_kind) = (true, DenoiseKind::LowDelay);
    };
    assert_eq!(p.change(None, BLOCKS, on), 0);
    let strip = LearnStrip::Bus(STREAM_STRIP);
    let mut room = LearnRoom::new(p.d.rate_hz());
    let mut told = Err("");
    // (Refused, too, without memory taken.)
    assert_eq!(asked(|| told = p.d.learn_stop_into(strip, &mut room)), 0);
    assert!(told.is_err());
    let n = asked(|| {
        told = p.d.learn_start(strip);
        p.play(500);
    });
    assert_eq!((n, told), (0, Ok(())));
    assert_eq!(asked(|| told = p.d.learn_stop_into(strip, &mut room)), 0);
    assert_eq!(told, Ok(()));
    let print = room.print();
    assert!(print.0.is_some());
    let n = p.change(None, BLOCKS, |s| s.stream.denoise_print = print.clone());
    assert_eq!(n, 0);
    // (As text and back: equal, but another copy.)
    let text = serde_json::to_string(&print).unwrap();
    drop(print);
    let n = p.change(None, BLOCKS, |s| {
        s.stream.denoise_print = serde_json::from_str::<NoisePrint>(&text).unwrap();
    });
    assert_eq!(n, 0);
    let n = p.change(None, BLOCKS, |s| {
        s.stream.denoise_print = NoisePrint::default()
    });
    assert_eq!(n, 0);
}

/// A plugin host that takes every block and gives nothing back.
struct NoHost;

impl Inserts for NoHost {
    fn submit(&self, _: u64, _: &[ChainAudio]) {}
    fn take(&self, _: u64, _: Duration) -> Option<Vec<ChainAudio>> {
        None
    }
}

/// The other things asked of the running desk: plugins put on and their delay grown, a
/// latency test, a recording's inputs in place of the routed, and the desk looked at.
#[test]
fn what_else_is_asked_takes_no_memory_on_the_desks_thread() {
    let mut p = Playing::new();
    let (channels, outputs) = p.d.shape();
    let chains = |l: u32| BTreeMap::from([(channel_chain(0), l), (MAIN_CHAIN, l)]);
    for (k, latency) in [10, 3_000, 9_000].into_iter().enumerate() {
        let (looked, taken) = (chains(latency), chains(latency));
        // (The host comes with the first of them.)
        let mut host = (k == 0).then(|| Arc::new(NoHost) as Arc<dyn Inserts>);
        let mut rings = Rings::new(channels);
        assert_eq!(asked(|| p.d.rings_wanted(&looked, &mut rings)), 0);
        rings.make();
        let mut old = None;
        let n = asked(|| {
            if host.is_some() {
                old = Some(p.d.set_plugins_in(host.take(), taken, &mut rings));
            } else {
                p.d.set_chains_in(taken, &mut rings);
            }
            p.play(BLOCKS);
        });
        drop(old);
        assert_eq!(n, 0, "chains of {latency} samples");
    }
    let mut played = inputs_marked(&[1], channels);
    let mut seen = Seen::with_room(channels, outputs);
    let mut told = Ok(());
    let n = asked(|| {
        p.d.swap_played(&mut played);
        told = p.d.start_round_trip(1, 2);
        // (Input 2 is never quiet: the test gives up, and says so.)
        p.play(900);
        p.d.seen_into(&mut seen);
    });
    assert_eq!((n, told), (0, Ok(())));
    assert!(!p.d.round_trip_active());
    assert_eq!(seen.round_trip, p.d.round_trip());
}
