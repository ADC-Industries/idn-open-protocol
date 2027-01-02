//! Tests of two roads to one source. All but the last run on pretend time.

use super::*;
use idn_sound::delay::{LearnSettings, Learned};
use idn_sound::time::Account;

const RATE: u32 = 48_000;
/// The samples in a block (2.5 ms).
const BLOCK: i64 = 120;

/// The numbers of `n` samples from `first` on.
fn samples(first: i64, n: i64) -> Stamp {
    Stamp::Samples {
        clock: Clock::Own(7),
        rate: RATE,
        first,
        end: first + n,
    }
}

/// Block number `n` of the usual ones.
fn block(n: i64) -> Stamp {
    samples(n * BLOCK, BLOCK)
}

/// Picture `n` by its stamps.
fn picture(n: i64) -> Stamp {
    Stamp::Time {
        timestamp: 1_000_000 + n * 166_667,
        timecode: n * 166_667,
        part: 0,
    }
}

/// A message of `n` samples from `first` on, each sample its own number (counted in 1/32768).
fn sound(first: i64, n: i64) -> Frame {
    let samples: Vec<f32> = (first..first + n).map(|s| s as f32 / 32768.0).collect();
    let channels = [samples.clone(), samples];
    let header = AudioHeader {
        fourcc: crate::media::FOURCC_IDF3,
        samples: n as u32,
        channels: 2,
        sample_rate: RATE,
        timecode: first * 10_000_000 / i64::from(RATE),
        timestamp: 5_000_000 + first * 10_000_000 / i64::from(RATE),
        metadata: None,
        account: Some(Account::taken(first, RATE, Clock::Own(7))),
    };
    Frame {
        kind: kind::AUDIO,
        scrambled: false,
        version: 0,
        ext: header.encode(),
        payload: crate::media::idf3_encode(&channels),
    }
}

fn header(f: &Frame) -> AudioHeader {
    AudioHeader::parse(&f.ext).unwrap()
}

/// A way for tests: from the second card.
fn second_way() -> Way {
    Way {
        to: Ipv4Addr::new(10, 0, 2, 5),
        from: Ipv4Addr::new(10, 0, 2, 9),
        interface: "eth1".into(),
    }
}

/// Both roads of a source, the second just come.
fn two_roads() -> Merge {
    let merge = Merge::new(SocketAddr::from(([10, 0, 1, 5], 29_200)), false);
    merge.came(1, SocketAddr::from(([10, 0, 2, 5], 29_200)), &second_way());
    merge
}

/// What an input makes of the sound of a [`Merge`]: the samples taken, and the lateness
/// learned as its sound does it.
struct Heard {
    t0: Instant,
    next: Option<i64>,
    learned: Learned,
}

impl Heard {
    fn new(t0: Instant) -> Self {
        Heard {
            t0,
            next: None,
            learned: Learned::new(LearnSettings::default()),
        }
    }

    /// Block `n` comes over `road`, `late_us` after its samples were taken.
    fn comes(&mut self, merge: &Merge, road: usize, n: i64, late_us: u64) {
        let taken_us = (n * BLOCK) as u64 * 1_000_000 / u64::from(RATE);
        let at = self.t0 + Duration::from_micros(taken_us + late_us);
        let f = sound(n * BLOCK, BLOCK);
        merge.pass(road, MediaKind::Audio, Ok(f), at, &mut |f, broken| {
            let h = header(&f.unwrap());
            let account = h.account.unwrap();
            assert!(!broken);
            assert!(
                self.next.is_none_or(|next| next == account.first),
                "block {n} over road {road}: a gap or a repeat"
            );
            self.next = Some(account.first + i64::from(h.samples));
            self.learned
                .arrived(&account, i128::from(taken_us + late_us) * 1000);
        });
    }
}

/// One road dies in mid-stream: every sample still comes, once and in order, and no more
/// lateness is learned than the roads themselves have.
#[test]
fn a_road_that_dies_leaves_no_gap_and_teaches_nothing() {
    let (merge, t0) = (two_roads(), Instant::now());
    let mut heard = Heard::new(t0);
    for n in 0..1000 {
        if n < 400 {
            heard.comes(&merge, 0, n, 400);
        }
        // (From here on the first says nothing more; it is found to be gone much later.)
        if n == 700 {
            merge.left(0);
        }
        heard.comes(&merge, 1, n, 900);
    }
    assert_eq!(heard.next, Some(1000 * BLOCK));
    assert!(heard.learned.worst() <= 900_000);
    let [first, second] = merge.stats().try_into().unwrap();
    assert!(!first.up && second.up);
    assert_eq!((first.sound.first, first.sound.duplicates), (400, 0));
    assert_eq!((second.sound.first, second.sound.duplicates), (600, 400));
    assert_eq!(first.sound.lost, 300, "until it was found to be gone");
    assert_eq!((second.sound.lost, second.sound.too_late), (0, 0));
}

/// A road far behind the other: its copies are second ones, neither late nor out of order,
/// and nothing is learned of them. How far it is behind is told.
#[test]
fn late_second_copies_count_as_second_copies_only() {
    let (merge, t0) = (two_roads(), Instant::now());
    let mut heard = Heard::new(t0);
    // (40 ms: 16 blocks.)
    for n in 0..1016 {
        if n < 1000 {
            heard.comes(&merge, 0, n, 300);
        }
        if n >= 16 {
            heard.comes(&merge, 1, n - 16, 40_000);
        }
    }
    assert_eq!(heard.next, Some(1000 * BLOCK));
    assert_eq!(heard.learned.worst(), 300_000);
    let [first, second] = merge.stats().try_into().unwrap();
    assert_eq!((first.sound.first, first.sound.lost), (1000, 0));
    let c = second.sound;
    assert_eq!((c.first, c.duplicates, c.lost, c.too_late), (0, 1000, 0, 0));
    assert!((c.behind_ms - 39.7).abs() < 0.1, "{}", c.behind_ms);
}

/// A road that returns joins without a step: nothing is handed on twice, nothing is missing,
/// and what it missed while it was gone isn't lost on it.
#[test]
fn a_road_that_returns_joins_without_a_step() {
    let (merge, t0) = (two_roads(), Instant::now());
    let mut heard = Heard::new(t0);
    for n in 0..900 {
        if n == 300 {
            merge.left(0);
        }
        if n == 600 {
            let at = SocketAddr::from(([10, 0, 1, 5], 29_200));
            merge.came(0, at, &second_way());
        }
        // The road that returns brings an older block first, then is the faster one.
        if n == 600 {
            heard.comes(&merge, 1, n, 500);
            heard.comes(&merge, 0, n - 2, 5500);
            heard.comes(&merge, 0, n - 1, 5500);
            heard.comes(&merge, 0, n, 5500);
            continue;
        }
        if !(300..600).contains(&n) {
            heard.comes(&merge, 0, n, 400);
        }
        heard.comes(&merge, 1, n, 500);
    }
    assert_eq!(heard.next, Some(900 * BLOCK));
    let [first, second] = merge.stats().try_into().unwrap();
    assert!(first.up && second.up);
    assert_eq!((first.sound.first, first.sound.duplicates), (599, 3));
    assert_eq!((second.sound.first, second.sound.duplicates), (301, 599));
    assert_eq!((first.sound.lost, first.sound.too_late), (0, 0));
}

/// Whichever road is ahead, by turns and by several blocks: all once, in order.
#[test]
fn the_roads_may_overtake_each_other() {
    let (mut lane, now) = (Lane::new(64), Instant::now());
    let mut taken = Vec::new();
    let mut at = [0, 0];
    // Each turn one road brings the next few it has.
    for (road, n) in [(0, 3), (1, 5), (0, 4), (1, 1), (1, 6), (0, 9), (1, 4)] {
        for _ in 0..n {
            if lane.offer(road, block(at[road]), false, now) == Verdict::Take {
                taken.push(at[road]);
            }
            at[road] += 1;
        }
    }
    assert_eq!(at, [16, 16]);
    assert_eq!(taken, (0..16).collect::<Vec<_>>());
    for road in [0, 1] {
        let c = lane.counts(road);
        assert_eq!((c.lost, c.too_late), (0, 0));
        assert_eq!(c.first + c.duplicates, 16);
    }
}

/// A block lost on one road comes over the other, if that one is not behind; one that comes
/// after a newer one was taken isn't handed on out of order.
#[test]
fn what_one_road_loses_the_other_brings() {
    let (mut lane, now) = (Lane::new(64), Instant::now());
    let mut offer = |road, n| lane.offer(road, block(n), false, now);
    for n in 0..10 {
        assert_eq!(offer(0, n), Verdict::Take);
        assert_eq!(offer(1, n), Verdict::Drop);
    }
    // 10 is lost on the first road.
    assert_eq!(offer(1, 10), Verdict::Take);
    assert_eq!(offer(0, 11), Verdict::Take);
    assert_eq!(offer(1, 11), Verdict::Drop);
    // 12 too, and the second is behind.
    assert_eq!(offer(0, 13), Verdict::Take);
    assert_eq!(offer(1, 12), Verdict::Drop);
    assert_eq!(offer(1, 13), Verdict::Drop);
    assert_eq!(offer(1, 14), Verdict::Take);
    assert_eq!(lane.counts(0).lost, 1);
    assert_eq!((lane.counts(1).too_late, lane.counts(1).lost), (1, 0));
}

/// Pictures go by their stamps, also when the source sets those back: a road that is level
/// with what was taken brings what follows, whatever its stamps.
#[test]
fn a_source_may_set_its_stamps_back() {
    let (mut lane, now) = (Lane::new(64), Instant::now());
    for n in [100, 101, 102, 3, 4, 5] {
        assert_eq!(lane.offer(0, picture(n), false, now), Verdict::Take);
    }
    for n in [100, 101, 102, 3, 4, 5] {
        assert_eq!(lane.offer(1, picture(n), false, now), Verdict::Drop);
    }
    assert_eq!(lane.counts(1).duplicates, 6);
    // Set back again while the first road is gone and the second had one missing: taken
    // once nothing else comes.
    assert_eq!(lane.offer(0, picture(6), false, now), Verdict::Take);
    assert_eq!(lane.offer(1, picture(1), false, now), Verdict::Drop);
    let later = now + STILL;
    assert_eq!(lane.offer(1, picture(2), false, later), Verdict::Take);
}

/// A picture that builds on the one before is taken only from a road that brought that one:
/// else it waits for the other road, and where none comes it is handed on as broken, so
/// that a whole one is asked for.
#[test]
fn a_picture_that_builds_on_a_missing_one_waits_for_the_other_road() {
    let (merge, now) = (two_roads(), Instant::now());
    let mut got = Vec::new();
    let mut comes = |road, n: i64, ms| {
        let changed = Frame {
            kind: kind::VIDEO,
            scrambled: false,
            version: 0,
            ext: VideoHeader {
                fourcc: crate::regions::FOURCC,
                width: 16,
                height: 16,
                frame_rate_n: 30,
                frame_rate_d: 1,
                aspect_ratio: 1.0,
                field_id: 0,
                stream: 1,
                timecode: n * 333_333,
                timestamp: 1_000_000 + n * 333_333,
                metadata: None,
            }
            .encode(),
            payload: Vec::new(),
        };
        let at = now + Duration::from_millis(ms);
        let before = got.len();
        merge.pass(road, MediaKind::Video, Ok(changed), at, &mut |f, broken| {
            let h = VideoHeader::parse(&f.unwrap().ext).unwrap();
            got.push((h.timecode / 333_333, broken));
        });
        got[before..].to_vec()
    };
    let none: [(i64, bool); 0] = [];
    assert_eq!(comes(0, 0, 0), [(0, false)]);
    assert_eq!(comes(1, 0, 1), none);
    // The first road loses 1, the second brings it: the first is ahead with 2 and 3, which
    // wait until the second has brought 2 too.
    assert_eq!(comes(1, 1, 34), [(1, false)]);
    assert_eq!(comes(0, 2, 66), none);
    assert_eq!(comes(0, 3, 99), none);
    assert_eq!(comes(1, 2, 100), [(2, false), (3, false)]);
    assert_eq!(comes(1, 3, 133), none);
    let first = merge.stats()[0].pictures;
    assert_eq!((first.first, first.duplicates, first.lost), (2, 1, 1));
    // The first road loses 4 and the second goes silent after it.
    assert_eq!(comes(1, 4, 166), [(4, false)]);
    assert_eq!(comes(0, 5, 200), none);
    let late = 166 + OTHER_WAIT.as_millis() as u64;
    assert_eq!(comes(0, 6, late), [(5, true), (6, false)]);
    assert_eq!(comes(0, 7, late + 33), [(7, false)]);
}

/// A road that joins ahead of the other: what it has first waits until the other has brought
/// all before it, so that the join skips nothing; from there on it is the faster one.
#[test]
fn a_road_that_joins_ahead_skips_nothing() {
    let merge = Merge::new(SocketAddr::from(([10, 0, 1, 5], 29_200)), false);
    let t0 = Instant::now();
    let mut heard = Heard::new(t0);
    // The first road is 20 ms behind: 8 blocks.
    for n in 0..200 {
        heard.comes(&merge, 0, n, 21_000);
    }
    merge.came(1, SocketAddr::from(([10, 0, 2, 5], 29_200)), &second_way());
    for n in 200..400 {
        heard.comes(&merge, 1, n + 8, 1000);
        assert!(heard.next >= Some(n * BLOCK), "nothing waits for the join");
        heard.comes(&merge, 0, n, 21_000);
    }
    assert_eq!(heard.next, Some(408 * BLOCK));
    let [first, second] = merge.stats().try_into().unwrap();
    // The first road brought all up to 207; there the second's wait was over.
    assert_eq!((first.sound.first, first.sound.duplicates), (208, 192));
    assert_eq!((second.sound.first, second.sound.duplicates), (200, 0));
    assert_eq!((first.sound.lost, second.sound.lost), (0, 0));
    assert_eq!((first.sound.too_late, second.sound.too_late), (0, 0));
}

/// One road joins blocks into bigger ones: of each only what the other hasn't brought is
/// taken, and the other's go on where that ends.
#[test]
fn joined_sound_is_taken_from_where_the_other_road_is() {
    let (mut lane, now) = (Lane::new(64), Instant::now());
    let mut offer = |road, first, n| lane.offer(road, samples(first, n), false, now);
    assert_eq!(offer(0, 0, 120), Verdict::Take);
    assert_eq!(offer(1, 0, 480), Verdict::TakeAfter(120));
    assert_eq!(offer(0, 120, 120), Verdict::Drop);
    assert_eq!(offer(0, 240, 120), Verdict::Drop);
    assert_eq!(offer(0, 360, 120), Verdict::Drop);
    assert_eq!(offer(0, 480, 120), Verdict::Take);
    assert_eq!(offer(0, 600, 120), Verdict::Take);
    assert_eq!(offer(0, 720, 120), Verdict::Take);
    assert_eq!(offer(0, 840, 120), Verdict::Take);
    assert_eq!(offer(1, 480, 480), Verdict::Drop);
    assert_eq!(offer(1, 960, 480), Verdict::Take);
    assert_eq!((lane.counts(0).lost, lane.counts(1).lost), (0, 0));
}

/// The rest of a joined block is the block without the samples the other road brought: its
/// numbers, its stamps and its samples.
#[test]
fn the_rest_of_a_block_keeps_its_place() {
    let merge = two_roads();
    let now = Instant::now();
    let mut got = Vec::new();
    for (road, f) in [(0, sound(0, 120)), (1, sound(0, 480))] {
        merge.pass(road, MediaKind::Audio, Ok(f), now, &mut |f, _| {
            got.push(f.unwrap());
        });
    }
    let whole = sound(120, 360);
    assert_eq!(got.len(), 2);
    assert_eq!(header(&got[1]).account, header(&whole).account);
    assert_eq!(header(&got[1]).samples, 360);
    assert_eq!(header(&got[1]).timecode, 25_000);
    assert_eq!(header(&got[1]).timestamp, 5_025_000);
    assert_eq!(got[1].payload, whole.payload);
}

/// A message that can't be read is lost on its road only while there is another; on the only
/// one it is told as ever.
#[test]
fn a_broken_message_is_told_where_no_other_road_has_it() {
    let merge = two_roads();
    let now = Instant::now();
    let mut told = 0;
    let bad = || Err(FrameError::BadText);
    merge.pass(0, MediaKind::Audio, bad(), now, &mut |_, _| told += 1);
    merge.left(1);
    merge.pass(0, MediaKind::Audio, bad(), now, &mut |_, _| told += 10);
    assert_eq!(told, 10);
    assert_eq!(merge.stats()[0].sound.lost, 1);
}

/// The source's metadata comes over both roads and is handed on once, also what the road
/// that went had not brought.
#[test]
fn metadata_is_handed_on_once() {
    let (mut texts, now) = (Texts::default(), Instant::now());
    texts.told("<a/>", now);
    texts.second(kind::METADATA, "<a/>", now);
    texts.second(kind::METADATA, "<b/>", now);
    texts.told("<b/>", now);
    texts.told("<c/>", now);
    // The first road goes, "d" and "d" again never heard over it.
    for x in ["<c/>", "<d/>", "<d/>"] {
        texts.second(kind::METADATA, x, now);
    }
    let d = || (kind::METADATA, "<d/>".to_owned());
    assert_eq!(texts.left_over(now), [d(), d()]);
    // One whose copy never came is forgotten.
    texts.second(kind::METADATA, "<e/>", now);
    assert!(texts.left_over(now + TEXT_KEPT).is_empty());
}

/// Does the worker's work until `done`, at most 15 s; the session is never lost meanwhile.
#[cfg(target_os = "linux")]
fn work(w: &mut Worker, what: &str, mut done: impl FnMut(&mut Worker) -> bool) {
    use crate::input::worker::Next;
    let end = Instant::now() + Duration::from_secs(15);
    let mut retry_at = None;
    while !done(w) {
        assert!(Instant::now() < end, "not in time: {what}");
        w.tick(&mut retry_at);
        if let Next::Message(m) = w.next_message(&mut retry_at) {
            assert_eq!(w.handle(m), None, "{what}");
        }
    }
}

/// An output and an input over two loopback subnets: both roads are taken into use, the
/// output counts one receiver, and when the road the session talks on is closed the sound
/// goes on over the other without a sample missing, in the same session; the closed road
/// comes back by itself.
#[cfg(target_os = "linux")]
#[test]
fn a_session_goes_on_over_the_other_road() {
    use crate::api::{AudioBlock, AudioOptions, Output, OutputConfig, Publisher, PublisherConfig};
    crate::roads::SIMULATE_ROADS.store(true, Ordering::Relaxed);
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        monitoring: false,
        link: Some(crate::link::LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    let port = idn_common::testing::test_port();
    let out = Output::new(
        &publisher,
        OutputConfig {
            port,
            networks: Some(crate::roads::Networks::both()),
            ..OutputConfig::new("Two roads")
        },
    )
    .unwrap();
    let cfg = InputConfig {
        link: Some(crate::link::LinkConfig::ephemeral()),
        machine: false,
        monitoring: false,
        ..InputConfig::new(&format!("127.0.0.1:{port}"))
    };
    let queue = crate::input::tests::queue();
    let mut w = Worker::new(cfg, queue, Arc::new(AtomicBool::new(false))).unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let (sink, ended, tap) = w.link_sink();
    let mut link = crate::link::connect(
        addr,
        &crate::link::LinkConfig::ephemeral(),
        None,
        Limits::default(),
        sink,
        Duration::from_secs(5),
    )
    .unwrap();
    (link.ended, link.tap) = (ended, tap);
    let sock = link.control.try_clone().unwrap();
    w.start_session(addr, sock, Some(link)).unwrap();

    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        // (Ends the feeder below also when a check fails.)
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _stop = Stop(&stop);
        s.spawn(|| {
            let mut first = 0;
            while !stop.load(Ordering::Relaxed) {
                let block = AudioBlock::new(RATE, vec![vec![0.25; 480]]);
                let opts = AudioOptions {
                    account: Some(Account::taken(first, RATE, Clock::Own(7))),
                    ..Default::default()
                };
                let _ = out.send_audio(block, opts);
                first += 480;
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        // What the application gets: the sound without a gap, and on how many networks.
        let (mut next, mut blocks, mut networks) = (None, 0, Vec::new());
        let mut events = |w: &mut Worker| {
            let events: Vec<_> = {
                let mut q = w.queue.q.lock_ok();
                std::iter::from_fn(|| q.pop_front()).collect()
            };
            for e in events {
                match e {
                    InputEvent::Audio(a) => {
                        let account = a.account.expect("the source numbers its samples");
                        assert!(next.is_none_or(|n| n == account.first), "a gap or a repeat");
                        next = Some(account.first + i64::from(a.header.samples));
                        blocks += 1;
                    }
                    InputEvent::Networks { up, .. } => networks.push(up),
                    InputEvent::State(ConnectionState::Lost(why)) => panic!("lost: {why}"),
                    _ => {}
                }
            }
            (blocks, networks.clone())
        };
        work(&mut w, "both roads", |w| events(w).1 == [2]);
        work(&mut w, "second copies", |w| {
            events(w);
            let roads = w.queue.stats_now().roads;
            roads.iter().map(|r| r.sound.duplicates).sum::<u64>() > 20
        });
        assert_eq!(out.receivers(), 1, "one receiver, on two roads");
        let link = w.session.link.as_ref().unwrap();
        link.close(crate::link::code::DONE, "a test's cut");
        work(&mut w, "on one road", |w| events(w).1 == [2, 1]);
        let before = events(&mut w).0;
        work(&mut w, "sound on one road", |w| events(w).0 > before + 20);
        assert_eq!(w.finding.last_addr, Some(([127, 0, 1, 1], port).into()));
        work(&mut w, "on two roads again", |w| events(w).1 == [2, 1, 2]);
        let before = events(&mut w).0;
        work(&mut w, "sound on both", |w| events(w).0 > before + 20);
        let st = w.queue.stats_now();
        assert_eq!((st.late, st.audio_lost), (0, 0));
    });
}
