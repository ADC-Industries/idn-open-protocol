//! What runs on a sound thread takes no memory and gives none back, from its very first
//! block on: a sound thread that asks the system for memory may wait for a thread that
//! holds it.
//!
//! Each part is made first (that takes memory, and is done elsewhere), then run with
//! every allocation, release and move of memory on this thread counted. The count must
//! be none: not after a warm-up, which would hide what is made at first use.

use idn_sound::convert::Position;
use idn_sound::delay::{Held, HoldSettings, LearnSettings, Learned, NetWait, Remembered};
use idn_sound::last::{Last, LastSettings};
use idn_sound::mail::{Answer, Kept, Mail};
use idn_sound::play::{Edge, PlaySettings, Player};
use idn_sound::ring::ring;
use idn_sound::time::{Account, Clock, sample_at, samples_up};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

const RATE: u32 = 48_000;
const BLOCK: usize = 64;
const MS: i64 = 1_000_000;
const SECOND: i128 = 1_000_000_000;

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

/// Noise in which every sample follows from its own number.
fn noise(n: i64) -> f32 {
    let mut z = (n as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 40) as f32 / (1u64 << 24) as f32 - 0.5
}

/// The counting itself counts: a test that could not fail proves nothing.
#[test]
fn an_allocation_is_counted() {
    assert!(asked(|| drop(std::hint::black_box(vec![0u8; 64]))) >= 2);
    assert_eq!(asked(|| ()), 0);
}

/// What is learned of a path's lateness, over more seconds than its window holds: a
/// second begins, a later lateness is seen, old seconds leave, all is forgotten, the
/// wait that is set changes. It begins with what is remembered from before, and that is told
/// again as it goes. At the end the clock goes back by more than the window.
#[test]
fn learning_a_paths_lateness_takes_no_memory() {
    let settings = LearnSettings::default();
    let mut learned = Learned::new(settings);
    let seconds = i128::from(settings.window_s) * 2 + 100;
    let before = Remembered {
        late_ns: 30 * MS,
        age_ns: 60 * SECOND as i64,
    };
    let mut held = 0;
    let n = asked(|| {
        std::hint::black_box(learned.remember(before, 0));
        for s in 0..seconds {
            for k in 0..20i128 {
                let now = s * SECOND + k * 50 * i128::from(MS);
                // Mostly a little late; now and then much, alone or in two seconds
                // side by side; and later within its second.
                let late = match (s % 37, k) {
                    (0, 19) | (1, 0) => 40 * MS,
                    (11, 7) => 25 * MS,
                    _ => MS + (k as i64 % 5) * 100_000,
                };
                learned.note(late, now);
                let account = Account::taken(sample_at(now, RATE), RATE, Clock::Site(1));
                std::hint::black_box(learned.arrived(&account, now));
                std::hint::black_box(learned.need(now));
                std::hint::black_box(learned.learned());
            }
            if s == seconds / 2 {
                learned.forget();
            }
            if s % 300 == 150 {
                let wait = match learned.settings().wait {
                    NetWait::Auto => NetWait::Ceiling(20 * MS),
                    NetWait::Ceiling(_) => NetWait::Fixed(20 * MS),
                    NetWait::Fixed(_) => NetWait::Auto,
                };
                learned.set(LearnSettings { wait, ..settings }, s * SECOND);
            }
        }
        held = learned.seconds();
        learned.note(MS, 0);
    });
    assert_eq!(n, 0);
    assert!(held >= settings.window_s as usize - 1, "{held}");
    assert_eq!(
        learned.seconds(),
        1,
        "nothing of a time that is still to come"
    );
}

/// The delay in force, as the delay wanted rises and falls over two hours.
#[test]
fn holding_a_delay_takes_no_memory() {
    let mut held = Held::new(HoldSettings::default());
    let n = asked(|| {
        for tick in 0..72_000i128 {
            let wanted = match tick % 3_000 {
                0..=40 => 30 * MS,
                1_500..=1_510 => 12 * MS,
                _ => 5 * MS + (tick as i64 % 7) * 50_000,
            };
            std::hint::black_box(held.follow(wanted, tick * 100 * i128::from(MS)));
        }
    });
    assert_eq!(n, 0);
}

/// An output's last stage: quiet sound, sound over the ceiling, a change of gain, and
/// its figures read.
#[test]
fn an_outputs_last_stage_takes_no_memory() {
    let mut last = Last::new(
        RATE,
        2,
        LastSettings {
            bits: Some(16),
            ..LastSettings::default()
        },
    );
    let mut block = [[0.0f32; BLOCK]; 2];
    let n = asked(|| {
        for b in 0..2_000i64 {
            let loud = if b % 50 < 5 { 3.0 } else { 0.4 };
            for (c, channel) in block.iter_mut().enumerate() {
                for (i, x) in channel.iter_mut().enumerate() {
                    *x = loud * noise(b * BLOCK as i64 + i as i64 + c as i64 * 7_777);
                }
            }
            if b % 400 == 399 {
                last.set_gain(if b % 800 == 399 { 0.5 } else { 1.0 });
            }
            last.process(&mut block);
            std::hint::black_box(last.stats());
        }
    });
    assert_eq!(n, 0);
    assert!(last.stats().limited > 0);
}

/// A path on the site clock, from its first block: sound written into the ring as it
/// arrives and played by its numbers, with gaps (short and long), a delay that rises a
/// little, rises much and falls again, and the player's figures read.
#[test]
fn writing_and_playing_by_numbers_takes_no_memory() {
    let (mut writer, reader) = ring(1 << 16);
    let mut player = Player::new(
        Edge::Site,
        RATE,
        RATE,
        vec![reader],
        PlaySettings::default(),
    )
    .expect("a player");
    let mut heard = 1_000_000i64;
    let mut arrived = heard - 4_000;
    let mut out = [0.0f32; BLOCK];
    let n = asked(|| {
        for b in 0..6_000i64 {
            // 6 ms; a little more for a while; much more for a while; back again.
            let delay_ns = match b {
                1_000..=1_999 => 7 * MS,
                3_000..=3_999 => 40 * MS,
                _ => 6 * MS,
            };
            let due = heard + BLOCK as i64 - samples_up(6 * MS, RATE);
            while arrived < due {
                // A few samples lost now and then, and a long stretch once.
                let lost =
                    arrived % 9_001 < 40 || (250_000..262_000).contains(&(arrived - 1_000_000));
                if !lost {
                    writer.write(arrived, &[noise(arrived)]);
                }
                arrived += 1;
            }
            player.play(Position::new(heard, 0.0), delay_ns, &mut [&mut out[..]]);
            std::hint::black_box((player.stats(), player.missing(0), player.delay_ns()));
            heard += BLOCK as i64;
        }
    });
    assert_eq!(n, 0);
    let missing = player.missing(0).expect("a channel").missing_samples;
    assert!(missing > 0, "gaps were played over");
}

/// A card on a clock of its own, from its first block: converted, its drift found, with
/// a gap and a change of delay.
#[test]
fn converting_for_a_card_on_its_own_clock_takes_no_memory() {
    let (mut writer, reader) = ring(1 << 16);
    let mut player = Player::new(
        Edge::Foreign,
        RATE,
        RATE,
        vec![reader],
        PlaySettings::default(),
    )
    .expect("a player");
    let pace = 1.0 + 80e-6;
    let start = 500_000.37;
    let mut arrived = start as i64 - 4_000;
    let mut out = [0.0f32; BLOCK];
    let look_ahead = player.look_ahead_ns();
    let n = asked(|| {
        for b in 0..6_000usize {
            let delay_ns = look_ahead
                + if (2_000..3_000).contains(&b) {
                    20 * MS
                } else {
                    6 * MS
                };
            let place = start + (b * BLOCK) as f64 * pace;
            let last = place + (BLOCK - 1) as f64 * pace;
            let due = (last - 6e-3 * f64::from(RATE)).floor() as i64 + 1;
            while arrived < due {
                if arrived % 70_001 >= 300 {
                    writer.write(arrived, &[noise(arrived)]);
                }
                arrived += 1;
            }
            let at = Position::new(place.floor() as i64, place.fract());
            player.play(at, delay_ns, &mut [&mut out[..]]);
            std::hint::black_box((player.stats(), player.found_ppm()));
        }
    });
    assert_eq!(n, 0);
    assert!(player.converts());
}

#[test]
fn taking_a_change_takes_no_memory() {
    // What the sound thread runs, and a change to it, both made elsewhere.
    let mail: Mail<Vec<f32>, Vec<f32>> = Mail::new();
    let _run = mail.begin();
    let mut kept = Kept::none();
    let mut runs = vec![0.0f32; 64];
    mail.turn(&mut kept, true, |change| change);
    let ticket = mail.post(vec![1.0; 64]).expect("posted");
    let asked = asked(|| {
        for _ in 0..3 {
            mail.turn(&mut kept, true, |new| std::mem::replace(&mut runs, new));
        }
    });
    assert_eq!(asked, 0);
    assert_eq!(runs[0], 1.0);
    // What it replaced is freed by whoever asked for the change.
    assert_eq!(mail.answer(&ticket), Some(Answer::Done(vec![0.0; 64])));
}
