//! A feed's picture and sound in pretend time: a flash and a click stamped alike, through
//! the decoder's queue and a pretend decoder on one side, and the sound engine and a
//! pretend device on the other. Nothing sleeps, and there is no device.

use super::*;
use crate::decode_queue::{Pending, Queue, Release, When};
use idn_open_protocol::codec::Codec;
use idn_open_protocol::media::VideoHeader;
use idn_sound::time::start_of;
use std::sync::Arc;

const MS: i64 = 1_000_000;
const SECOND: i64 = 1_000 * MS;
const RATE: u32 = 48_000;
/// Samples in a block of sound and of the device: 5 ms.
const BLOCK: usize = 240;
/// The run begins here on the site's timeline, and here on the monotonic clock.
const START: i64 = 1_000 * SECOND;
const MONO: i64 = 77 * SECOND;
const SITE: Clock = Clock::Site(0x51DE);
/// A picture every 20 ms.
const PICTURE: i64 = 20 * MS;
/// The pretend decoder takes this long.
const DECODE: i64 = 15 * MS;

/// How a run is set up. Times in nanoseconds.
#[derive(Clone, Copy)]
struct Run {
    /// How long the network takes for pictures and for sound.
    pictures_late: i64,
    sound_late: i64,
    /// How long the device holds a block.
    latency: i64,
    screen_ms: f64,
    /// The delay of the wall this screen is part of.
    wall: Option<i64>,
    /// The site's clock is known here from so long into the run on: until then the time is
    /// read from this machine's own.
    told: i64,
}

const PLAIN: Run = Run {
    pictures_late: 8 * MS,
    sound_late: 3 * MS,
    latency: 30 * MS,
    screen_ms: 0.0,
    wall: None,
    told: 0,
};

fn unit(n: i64) -> CompressedVideo {
    CompressedVideo {
        header: VideoHeader {
            fourcc: Codec::H264.fourcc(),
            width: 1920,
            height: 1080,
            frame_rate_n: 50,
            frame_rate_d: 1,
            aspect_ratio: 16.0 / 9.0,
            field_id: 0,
            stream: 1,
            timecode: n * 10,
            timestamp: 0,
            metadata: None,
        },
        codec: Codec::H264,
        keyframe: true,
        data: Vec::new(),
        extra: Vec::new(),
        pts: n * 10,
        dts: n * 10,
        received: Instant::now(),
        present_at: None,
        present_site_us: None,
    }
}

/// For each whole second of the run from the fifth on: when its flash was shown and its
/// click heard, after the moment both are stamped with.
fn run(set: Run) -> Vec<(i64, i64)> {
    const SECONDS: i64 = 9;
    let mut engine = Engine::new(settings(60.0, Some(set.screen_ms)));
    let (mut queue, mut inside) = (Queue::default(), Pending::default());
    let mut decoding: Vec<(u64, i64)> = Vec::new();
    let mut playing = None;
    let mut shown = vec![0; SECONDS as usize + 1];
    let mut heard = vec![(0.0f32, 0i64); SECONDS as usize + 1];
    let (mut blocks, mut pictures) = (0i64, 0i64);
    let first = START / SECOND * i64::from(RATE);
    for ms in 0..SECONDS * 1_000 {
        let t = ms * MS;
        let known = t >= set.told;
        let (begun, clock) = match known {
            true => (START, SITE),
            false => (MONO, Clock::Own(1)),
        };
        let now = Now {
            ns: Ns::from(begun + t),
            clock,
            mono: MONO + t,
        };
        // Sound: a click at each whole second.
        while (blocks + 1) * 5 * MS + set.sound_late <= t {
            let from = first + blocks * BLOCK as i64;
            let row: Vec<f32> = (0..BLOCK as i64)
                .map(|i| {
                    let click = (from + i) % i64::from(RATE) == 0;
                    if click { 0.8 } else { 0.0 }
                })
                .collect();
            let account = Account::taken(from, RATE, SITE);
            let taken = (start_of(from, RATE) - Ns::from(START)) as i64;
            let block = Block {
                channels: &[row],
                rate: RATE,
                timestamp: 0,
                account: Some(account),
                trip: None,
                present: set.wall.map(|w| MONO + taken + w),
                present_site_us: None,
            };
            engine.sound(&block, &[0, 1], 1.0, &now, || {
                let (input, out) = timed::ends(RATE, 2);
                playing = Some(Playing::new(out, RATE, 0));
                Some(input)
            });
            blocks += 1;
        }
        // Pictures, each stamped with the site's time.
        while pictures * PICTURE + set.pictures_late <= t {
            let stamp = pictures * PICTURE;
            let came = now.mono;
            let at = match set.wall {
                Some(w) => When::At(MONO + stamp + w),
                None => {
                    let stamped = Some(Ns::from(START + stamp));
                    let site = stamped.filter(|_| known);
                    When::stamped(engine.place(stamped, site, came, &now), came)
                }
            };
            let v = unit(pictures);
            assert!(queue.take_shared(&v, Arc::default(), at, Some(&inside), came));
            pictures += 1;
        }
        // The player's turn, every 2 ms.
        if ms % 2 == 0 {
            for r in queue.ready() {
                engine.ready(&r, &now);
            }
            let delay = engine.follow(&now);
            assert!(delay < 250 * MS, "{ms} ms: pictures wait {delay} ns");
            queue.follow(delay);
            while let Some(us) = queue.due(now.mono).map(|w| w.us) {
                queue.fed(&mut inside);
                decoding.push((us, t + DECODE));
            }
            while decoding.first().is_some_and(|(_, at)| *at <= t) {
                let (us, _) = decoding.remove(0);
                let at = match queue.release(&mut inside, us, now.mono) {
                    Release::At(at) => at - MONO,
                    Release::Now => t,
                    Release::Late => panic!("picture {us} dropped"),
                };
                let stamp = us as i64 * PICTURE;
                if stamp % SECOND == 0 {
                    shown[(stamp / SECOND) as usize] = at - stamp;
                }
            }
        }
        // The device's block.
        if ms % 5 == 0
            && let Some(p) = &mut playing
        {
            let mut mix = [0.0; 2 * BLOCK];
            p.block_at(&mut mix, set.latency, 0, now.ns, now.clock);
            for (i, f) in mix.as_chunks::<2>().0.iter().enumerate() {
                assert_eq!(f[0], f[1], "one channel is on both sides");
                let at = t + set.latency + i as i64 * SECOND / i64::from(RATE);
                let slot = &mut heard[(at / SECOND) as usize];
                if f[0] > slot.0 {
                    *slot = (f[0], at % SECOND);
                }
            }
        }
    }
    (5..SECONDS as usize)
        .map(|s| {
            assert!(heard[s].0 > 0.3, "no click in second {s}: {:?}", heard[s]);
            (shown[s], heard[s].1)
        })
        .collect()
}

/// Flash and click of one moment are seen and heard together, whichever of the two needs
/// longer: the device, or the pictures' way through network and decoder.
#[test]
fn picture_and_sound_are_together() {
    let slow_device = Run {
        latency: 90 * MS,
        ..PLAIN
    };
    let slow_pictures = Run {
        pictures_late: 60 * MS,
        ..PLAIN
    };
    for set in [PLAIN, slow_device, slow_pictures] {
        for (shown, heard) in run(set) {
            assert!(
                (shown - heard).abs() <= 2 * MS,
                "{shown} shown, {heard} heard"
            );
            // Late enough for both, and no later than there is a reason for.
            let sound = 5 * MS + set.sound_late + set.latency;
            let pictures = set.pictures_late + DECODE + 2 * SECOND / 60;
            let need = sound.max(pictures);
            assert!(
                (need..need + 40 * MS).contains(&heard),
                "{heard}, needed {need}"
            );
        }
    }
}

/// The feed is there before this machine knows the site's clock: the pictures go on through
/// the change and never wait for a time of the old clock (looked at in the run), and are
/// with their sound some seconds later.
#[test]
fn a_feed_goes_on_when_the_sites_clock_is_told() {
    let set = Run {
        told: 2 * SECOND,
        ..PLAIN
    };
    for (shown, heard) in run(set).into_iter().skip(2) {
        assert!((shown - heard).abs() <= 20 * MS, "{shown} and {heard}");
        assert!(shown < 150 * MS, "{shown} shown");
    }
}

/// The time a screen is said to take is given to the pictures: they are handed to it that
/// much before the sound is heard.
#[test]
fn a_slow_screen_gets_its_pictures_earlier() {
    let set = Run {
        screen_ms: 50.0,
        ..PLAIN
    };
    for (shown, heard) in run(set) {
        let ahead = heard - shown;
        assert!((ahead - 50 * MS).abs() <= 2 * MS, "{ahead} ahead");
    }
}

/// On a wall the sound is heard at the wall's moments, where its pictures are shown.
#[test]
fn a_wall_s_sound_is_heard_at_its_moment() {
    let wall = 200 * MS;
    let set = Run {
        wall: Some(wall),
        ..PLAIN
    };
    for (shown, heard) in run(set) {
        assert_eq!(shown, wall);
        assert!((heard - wall).abs() <= 2 * MS, "{heard}");
    }
}

/// Sound that stops leaves the pictures to themselves, and a device with no output has no
/// sound for them to wait for.
#[test]
fn without_sound_the_pictures_go_on() {
    let mut engine = Engine::new(settings(60.0, None));
    let at = |ms: i64| Now {
        ns: Ns::from(START + ms * MS),
        clock: SITE,
        mono: MONO + ms * MS,
    };
    let row = [vec![0.0; BLOCK]];
    let block = Block {
        channels: &row,
        rate: RATE,
        timestamp: 0,
        account: None,
        trip: None,
        present: None,
        present_site_us: None,
    };
    engine.sound(&block, &[0], 1.0, &at(0), || None);
    assert_eq!((engine.end.is_none(), engine.heard), (true, None));
    engine.sound(&block, &[0], 1.0, &at(0), || Some(timed::ends(RATE, 2).0));
    assert_eq!(engine.heard, Some(at(0).mono));
    engine.follow(&at(1_999));
    assert!(engine.heard.is_some());
    engine.follow(&at(2_001));
    assert!(engine.heard.is_none());
    assert!(engine.end.is_some(), "it goes on where it was");
    engine.stopped();
    assert!(engine.end.is_none());
}

/// Another clock, years off, is read for one moment while pictures come and are ready, and
/// while the delay is looked at: each picture lies where it would without, and the delay
/// stays. Read from one moment on it is gone by, and all is learned anew.
#[test]
fn one_odd_moment_of_the_clock_moves_no_picture() {
    let run = |odd: &dyn Fn(i64) -> bool| {
        let mut engine = Engine::new(settings(60.0, None));
        let mut seen = Vec::new();
        for ms in 0..4_000 {
            let own = Ns::from(MONO + ms * MS);
            let now = Now {
                ns: if odd(ms) {
                    own + Ns::from(START) * 1_000
                } else {
                    own
                },
                clock: if odd(ms) { SITE } else { Clock::Own(1) },
                mono: MONO + ms * MS,
            };
            // A picture every 20 ms, up to 7 ms late, and ready 12 ms later.
            if ms % 20 == ms / 20 % 7 {
                let stamp = START + ms / 20 * 20 * MS;
                let at = engine.place(Some(Ns::from(stamp)), None, now.mono, &now);
                let ready = Ready {
                    stamp: at,
                    came: now.mono,
                    ready: now.mono + 12 * MS,
                    held: 0,
                };
                engine.ready(&ready, &now);
                seen.push(at);
            }
            seen.push(engine.follow(&now));
        }
        seen
    };
    let plain = run(&|_| false);
    assert!(run(&|ms| [504, 2_002, 2_003, 3_003].contains(&ms)) == plain);
    assert!(run(&|ms| ms >= 2_000) != plain);
}

/// Nothing comes for 60 ms, three times, and then all of it. If the program stood still, its
/// pictures ask for no longer delay than before, also those that were still kept from a slow
/// decoder; if it was the network, they do.
#[test]
fn pictures_that_lay_here_while_the_program_stood_still_ask_for_nothing() {
    let more = |program: bool, decode: i64| {
        let mut engine = Engine::new(settings(60.0, None));
        // (It is told of stops with another feed as with the first.)
        engine.new_feed();
        let (mut queue, mut inside) = (Queue::default(), Pending::default());
        let mut decoding: Vec<(u64, i64)> = Vec::new();
        let (mut pictures, mut usual, mut delay) = (0i64, 0, 0);
        // The player's turn, every 2 ms.
        for ms in (0..18_000i64).step_by(2) {
            let mut stands = [6_000, 10_000, 14_000].iter().map(|s| *s..*s + 60);
            let stands = stands.any(|s| s.contains(&ms));
            if stands && program {
                continue;
            }
            let t = ms * MS;
            let now = Now {
                ns: Ns::from(START + t),
                clock: SITE,
                mono: MONO + t,
            };
            engine.awake(&now);
            while !stands && pictures * PICTURE + 2 * MS <= t {
                let at = When::stamped(MONO + pictures * PICTURE, now.mono);
                let v = unit(pictures);
                assert!(queue.take_shared(&v, Arc::default(), at, Some(&inside), now.mono));
                pictures += 1;
            }
            while let Some(us) = queue.due(now.mono).map(|w| w.us) {
                queue.fed(&mut inside);
                decoding.push((us, t + decode));
            }
            // (The decoder goes on by itself.)
            while decoding.first().is_some_and(|(_, at)| *at <= t) {
                let (us, _) = decoding.remove(0);
                queue.release(&mut inside, us, now.mono);
            }
            for r in queue.ready() {
                engine.ready(&r, &now);
            }
            delay = engine.follow(&now);
            queue.follow(delay);
            engine.sleeps(Duration::from_millis(2), &now);
            if ms == 5_000 {
                usual = delay;
            }
        }
        delay - usual
    };
    for decode in [10 * MS, 130 * MS] {
        let own = more(true, decode);
        assert!(own.abs() < 2 * MS, "its own stop: {own} ns more");
        let network = more(false, decode);
        assert!(network > 50 * MS, "the network's: {network} ns more");
    }
}

/// A feed without numbers is started again within a second, and its sound comes 25 ms later
/// against its stamps than that of the program before. Told that it was connected to again,
/// no more is waited for than for one that has just begun; not told, all of it is taken for
/// late.
#[test]
fn a_feed_started_again_is_not_late_against_the_one_before() {
    let learned = |told: bool| {
        let mut engine = Engine::new(settings(60.0, None));
        let mut kept = None;
        for (began, way) in [(0, 12), (2_700, 37)] {
            if told && began > 0 {
                engine.connected();
            }
            for b in 0..200 {
                let taken = (began + b * 10) * MS;
                let came = taken + way * MS;
                let now = Now {
                    ns: Ns::from(START + came),
                    clock: SITE,
                    mono: MONO + came,
                };
                let block = Block {
                    channels: &[vec![0.5; 2 * BLOCK]],
                    rate: RATE,
                    timestamp: (1_700_000_000 * SECOND + taken) / 100,
                    account: None,
                    trip: None,
                    present: None,
                    present_site_us: None,
                };
                engine.sound(&block, &[0, 1], 1.0, &now, || {
                    let (input, out) = timed::ends(RATE, 2);
                    kept = Some(out);
                    Some(input)
                });
            }
        }
        assert!(kept.is_some());
        let end = engine.end.as_ref().expect("the output was started");
        end.network_ns().expect("sound has come").1
    };
    let (told, not_told) = (learned(true), learned(false));
    assert!(told <= 10 * MS, "{told} ns");
    assert!(not_told > 20 * MS, "{not_told} ns");
}

/// Left and right are the channels picked (one picked, or a feed of one channel: on both; a
/// channel the feed hasn't, or none picked: silent), and a new level is reached without a
/// step.
#[test]
fn channels_are_picked_and_the_level_moves_over_a_block() {
    let block = vec![vec![1.0; 4], vec![2.0; 4], vec![3.0; 4]];
    let (mut rows, mut level) = (<[Vec<f32>; 2]>::default(), None);
    for (picked, left, right) in [
        (&[2, 0][..], 3.0, 1.0),
        (&[1], 2.0, 2.0),
        (&[0, 9], 1.0, 0.0),
        (&[], 0.0, 0.0),
    ] {
        place(&mut rows, &block, picked, 1.0, &mut level);
        assert_eq!(rows, [vec![left; 4], vec![right; 4]], "{picked:?}");
    }
    place(&mut rows, &block[..1], &[0, 1], 0.5, &mut level);
    assert_eq!(rows, [[0.875, 0.75, 0.625, 0.5]; 2]);
    place(&mut rows, &block[..1], &[0, 1], 0.5, &mut level);
    assert_eq!(rows, [[0.5; 4]; 2]);
}

/// The screen's own delay is nothing unless it is said, and never out of bounds; a refresh
/// rate that isn't one is taken as the usual.
#[test]
fn settings_from_what_the_app_says() {
    let s = settings(50.0, None);
    assert_eq!(
        (s.refresh_ns, s.draw_ns, s.screen_ns),
        (20 * MS, 40 * MS, 0)
    );
    assert_eq!(settings(0.0, None).refresh_ns, 16_666_666);
    assert_eq!(s.learn, LearnSettings::default().just_started());
    assert_eq!(settings(60.0, Some(35.5)).screen_ns, 35_500_000);
    assert_eq!(settings(60.0, Some(9_000.0)).screen_ns, 500 * MS);
    assert_eq!(settings(60.0, Some(-1.0)).screen_ns, 0);
    assert_eq!(settings(60.0, Some(f64::NAN)).screen_ns, 0);
}
