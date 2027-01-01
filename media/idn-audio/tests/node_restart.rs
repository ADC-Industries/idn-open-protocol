//! A clip plays on a card while this machine's IDN Node is started again, in pretend time:
//! what the Node says of its clock goes the way it goes in a program
//! (`idn_open_protocol::node::clock`), and the blocks and the card read the time by it
//! (`idn_audio::timed`). Nothing sleeps, and there is no card and no Node.
//!
//! (A file of its own: the clock heard is the whole process's.)

use idn_audio::timed::{at, ends};
use idn_open_protocol::node::clock::{
    ClockInfo, clear_here, forget_here, is_ptp_grandmaster, set_here, site_clock_of, status,
};
use idn_open_protocol::ptp::Mapping;
use idn_sound::counted::Counted;
use idn_sound::time::{Clock, Ns};
use idn_sound::unheard::Unheard;
use std::sync::{Mutex, PoisonError};

/// One run at a time: the clock heard is one for all.
static ALONE: Mutex<()> = Mutex::new(());

const RATE: u32 = 48_000;
const MS: i64 = 1_000_000;
/// The clip's block and the card's, in samples: 5 and 10 ms.
const BLOCK: usize = 240;
const CARD: usize = 480;
/// This machine was started some days ago, and the site counts from 1970.
const BEGUN: i64 = 399_000_000 * MS;
const SITE: Ns = 1_797_846_272_441_330_000;
const LEADER: &str = "00-1d-00-00-00-00-00-07";
const ANOTHER: &str = "00-1d-00-00-00-00-00-08";
const ITSELF: &str = "00-1d-00-00-00-00-00-01";

/// This machine's clock `ms` into a run.
fn mono(ms: i64) -> i64 {
    BEGUN + ms * MS
}

/// What the Node says `ms` into a run: its state, whose clock, and how far that is from the
/// first leader's, in nanoseconds.
fn said(ms: i64, state: &str, locked: bool, leader: &str, off_ns: i64) -> ClockInfo {
    ClockInfo {
        state: state.into(),
        locked,
        grandmaster: leader.into(),
        offset_ns: 0.0,
        delay_ns: 0.0,
        mapping: Some(Mapping {
            mono_ns: mono(ms),
            site_ns: Ns::from(mono(ms)) + SITE + Ns::from(off_ns),
            rate: 1.0,
        }),
    }
}

/// How a run was heard.
struct Heard {
    /// The samples that were silent on the card after its first second.
    silent: usize,
    /// Whether the source was ever told as not heard.
    unheard: bool,
    taken_anew: u64,
}

/// `seconds` of a clip that gives no numbers, on a card. `node(ms)` is what the Node says at
/// that time, asked ten times a second. `keeps`: its time goes on as it was when that is
/// another clock than before.
fn play(seconds: i64, keeps: bool, node: impl Fn(i64) -> Option<ClockInfo>) -> Heard {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    forget_here();
    let (mut end, mut out) = ends(RATE, 1);
    if keeps {
        end = end.keeps_its_clock();
    }
    let (mut counted, mut unheard) = (Counted::default(), Unheard::default());
    let mut heard = Heard {
        silent: 0,
        unheard: false,
        taken_anew: 0,
    };
    for ms in (0..seconds * 1_000).step_by(5) {
        if ms % 100 == 0
            && let Some(info) = node(ms)
        {
            set_here(info);
        }
        end.numbered_by(None);
        let (now, clock) = end.read_at(mono(ms));
        let stamp = Ns::from(ms * MS) + SITE;
        let account = counted.account(Some(stamp), RATE, BLOCK, now);
        end.arrived_at(&account, &[vec![0.25f32; BLOCK]], now, clock);
        heard.unheard |= unheard.note(end.missing_samples(), RATE, now);
        let (waited, learned) = end.network_ns().expect("a block has come");
        assert!(waited.max(learned) <= 15 * MS, "{ms} ms: {learned} ns");
        if ms % 10 == 0 {
            let mut mix = vec![0.0f32; CARD];
            let (now, clock) = out.read_at(mono(ms + 3));
            out.add_at(&mut mix, 1, 5 * MS, now, clock);
            if ms >= 1_000 {
                heard.silent += mix.iter().filter(|x| x.abs() < 0.2).count();
            }
        }
    }
    heard.taken_anew = end.taken_anew();
    let card = end.plays().expect("it plays");
    assert_eq!(card.stalls, 0, "the card was called all the time");
    if heard.silent == 0 {
        assert!(card.silent_ms == 0.0, "{} ms", card.silent_ms);
    } else {
        assert!(card.silent_ms < 300.0, "{} ms", card.silent_ms);
    }
    forget_here();
    heard
}

/// The Node is locked, is gone for three seconds, listens, follows for ten seconds with a
/// mapping that wanders, and is locked: nothing of the clip is missing where it is locked to
/// the clock it had, and one short gap where it is another's, close by or far off.
#[test]
fn a_clip_plays_on_while_the_node_is_started_again() {
    for (leader, off_ns) in [
        (LEADER, 40_000),
        (ANOTHER, 40_000),
        (ANOTHER, 30 * MS),
        (ANOTHER, -30 * MS),
        (ANOTHER, 3_600_000 * MS),
    ] {
        let heard = play(40, false, |ms| match ms {
            0..10_000 => Some(said(ms, "slave", true, LEADER, 0)),
            10_000..13_000 => None,
            13_000..16_000 => Some(said(ms, "listening", false, ITSELF, -7_000 * MS)),
            16_000..26_000 => {
                assert!(is_ptp_grandmaster(LEADER), "{ms} ms: the one it had");
                let wanders = (ms / 100 % 7 - 3) * 100 * MS;
                Some(said(ms, "slave", false, leader, wanders))
            }
            _ => Some(said(ms, "slave", true, leader, off_ns)),
        });
        let what = format!("{leader}, {off_ns} ns off");
        assert!(!heard.unheard, "{what}");
        assert!(
            heard.silent < 3 * RATE as usize / 10,
            "{what}: {}",
            heard.silent
        );
        if leader == LEADER {
            assert_eq!((heard.silent, heard.taken_anew), (0, 0), "{what}");
        }
    }
}

/// The Node runs in the program itself and is stopped for four seconds, then started: it
/// listens, follows with a mapping that wanders, and is locked to the clock it had. Nothing
/// of the clip is missing, though no Node says anything meanwhile.
#[test]
fn a_clip_plays_on_while_the_node_in_the_program_is_started_again() {
    let heard = play(40, false, |ms| match ms {
        0..10_000 => Some(said(ms, "slave", true, LEADER, 0)),
        10_000..14_000 => {
            if ms == 10_000 {
                clear_here();
            }
            assert_eq!(status(), None, "{ms} ms: no Node");
            assert!(is_ptp_grandmaster(LEADER), "{ms} ms: the one it had");
            None
        }
        14_000..17_000 => Some(said(ms, "listening", false, ITSELF, -7_000 * MS)),
        17_000..27_000 => {
            let wanders = (ms / 100 % 7 - 3) * 100 * MS;
            Some(said(ms, "slave", false, LEADER, wanders))
        }
        _ => Some(said(ms, "slave", true, LEADER, 40_000)),
    });
    assert!(!heard.unheard);
    assert_eq!((heard.silent, heard.taken_anew), (0, 0));
}

/// The clip begins before the Node is locked for the first time: it is heard, and is again
/// after one short gap when the site's clock is there.
#[test]
fn a_clip_that_began_before_the_first_lock_is_heard() {
    let heard = play(20, false, |ms| match ms {
        0..10_000 => Some(said(ms, "slave", false, LEADER, ms % 700 * MS)),
        _ => Some(said(ms, "slave", true, LEADER, 0)),
    });
    assert!(!heard.unheard);
    assert!(heard.silent < 3 * RATE as usize / 10, "{}", heard.silent);
    assert_eq!(heard.taken_anew, 1);
}

/// The same for sound that keeps its clock: nothing of it is missing or silent, whatever
/// clock is heard first, and whichever takes its place.
#[test]
fn a_clip_that_keeps_its_clock_plays_on_by_any_other() {
    for (first, leader, off_ns) in [
        (false, LEADER, 0),
        (true, ANOTHER, 40_000),
        (true, ANOTHER, 30 * MS),
        (true, ANOTHER, -3_600_000 * MS),
    ] {
        let heard = play(20, true, |ms| match ms {
            0..10_000 => Some(said(ms, "slave", first, LEADER, 0)),
            _ => Some(said(ms, "slave", true, leader, off_ns)),
        });
        let what = format!("{leader}, {off_ns} ns off, locked at first: {first}");
        assert!(!heard.unheard, "{what}");
        assert_eq!((heard.silent, heard.taken_anew), (0, 0), "{what}");
    }
}

/// Its time goes on without a step when the site's clock is heard, for the blocks and for the
/// card; and goes over to that clock once the sound is numbered by it, or before any sound.
#[test]
fn sound_goes_over_to_the_clock_it_is_numbered_by() {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    forget_here();
    let (end, mut out) = ends(RATE, 1);
    let mut end = end.keeps_its_clock();
    let own = end.read_at(mono(0));
    assert_eq!((own, out.read_at(mono(0))), (at(mono(0)), own));
    let account = Counted::default().account(None, RATE, BLOCK, own.0);
    end.arrived_at(&account, &[vec![0.25f32; BLOCK]], own.0, own.1);
    set_here(said(0, "slave", true, LEADER, 0));
    let site = site_clock_of(LEADER).expect("locked");
    for ms in [5, 500] {
        let goes_on = (own.0 + Ns::from(ms * MS), own.1);
        end.numbered_by(None);
        assert_eq!(end.read_at(mono(ms)), goes_on);
        assert_eq!(out.read_at(mono(ms)), goes_on);
    }
    end.numbered_by(Some(site));
    let by_it = (Ns::from(mono(600)) + SITE, site);
    assert_eq!(end.read_at(mono(600)), by_it);
    assert_eq!(out.read_at(mono(600)), by_it);
    // No sound has come yet: by the clock that is heard.
    forget_here();
    let (end, _) = ends(RATE, 1);
    let mut end = end.keeps_its_clock();
    set_here(said(0, "slave", true, LEADER, 0));
    assert_eq!(end.read_at(mono(600)), by_it);
    forget_here();
}

/// Should the card ever go by another clock than the blocks, for whatever reason, nothing is
/// heard though every figure looks well: told as that after some three seconds of it.
#[test]
fn a_card_on_another_clock_than_the_blocks_is_told_as_not_heard() {
    let (mut end, mut out) = ends(RATE, 1);
    let (mut counted, mut unheard) = (Counted::default(), Unheard::default());
    let mut told = None;
    for ms in (0..12_000).step_by(5) {
        let own = Ns::from(mono(ms));
        let account = counted.account(None, RATE, BLOCK, own + SITE);
        end.arrived_at(
            &account,
            &[vec![0.25f32; BLOCK]],
            own + SITE,
            Clock::Site(7),
        );
        if unheard.note(end.missing_samples(), RATE, own + SITE) {
            told.get_or_insert(ms);
        }
        if ms % 10 == 0 {
            let mut mix = vec![0.0f32; CARD];
            // (From the fourth second on.)
            let (now, clock) = match ms < 4_000 {
                true => (own + SITE, Clock::Site(7)),
                false => (own, Clock::Own(3)),
            };
            out.add_at(&mut mix, 1, 5 * MS, now, clock);
        }
    }
    let told = told.expect("it is told");
    assert!((6_900..=9_000).contains(&told), "{told} ms");
}
