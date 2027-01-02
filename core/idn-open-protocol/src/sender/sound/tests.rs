//! The sound's thread with pretend time: what each receiver gets of a run of blocks, whatever
//! the pictures and the other receivers do.

use super::*;
use std::sync::mpsc;

/// What a path took, in order: each block's timecode.
type Got = Arc<Mutex<Vec<i64>>>;

/// 100 ns units in the samples of a block at 48 kHz.
fn units(samples: usize) -> i64 {
    samples as i64 * 10_000_000 / 48_000
}

/// Block `k` of a run of blocks of `samples` samples at 48 kHz, its timecode where it starts.
fn block(k: i64, samples: usize) -> Arc<MediaFrame> {
    let at = k * samples as i64 * 10_000_000 / 48_000;
    Arc::new(MediaFrame {
        audio: crate::samples::Samples::share(vec![vec![0.5; samples]; 2]),
        sample_rate: 48_000,
        timecode: at,
        timestamp: at,
        ..Default::default()
    })
}

/// The timecodes of blocks `of` of `samples` samples.
fn times(of: impl IntoIterator<Item = i64>, samples: usize) -> Vec<i64> {
    of.into_iter().map(|k| block(k, samples).timecode).collect()
}

fn header(m: &[u8]) -> crate::media::AudioHeader {
    let (f, _) = Frame::decode(m, &Default::default()).unwrap().unwrap();
    assert_eq!(f.kind, kind::AUDIO);
    crate::media::AudioHeader::parse(&f.ext).unwrap()
}

/// A path that takes everything at once.
fn taking(got: &Got) -> SoundWay {
    let got = got.clone();
    SoundWay::Test(Box::new(move |m| {
        got.lock_ok().push(header(&m).timecode);
        true
    }))
}

/// A control connection that takes everything, and what was written on it.
fn written() -> (Sink, Arc<Mutex<Vec<Vec<u8>>>>) {
    let out: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let to = out.clone();
    let sink: Sink = Box::new(move |m: &[u8]| {
        to.lock_ok().push(m.to_vec());
        Ok(())
    });
    (sink, out)
}

/// A control connection whose first write waits until `open` is dropped: it says on `begun`
/// when it is in it.
fn stuck(got: &Got) -> (Sink, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let got = got.clone();
    let ((begins, begun), (open, gate)) = (mpsc::channel(), mpsc::channel::<()>());
    let sink: Sink = Box::new(move |m: &[u8]| {
        let _ = begins.send(());
        // (An error once `open` is gone: the connection is read again.)
        let _ = gate.recv();
        got.lock_ok().push(header(m).timecode);
        Ok(())
    });
    (sink, begun, open)
}

/// A receiver that asked for sound, on `at`, its control connection `sink`.
fn receiver(at: Whereabouts, sink: Sink) -> SoundSide {
    let wants = Wants {
        audio: true,
        ..Default::default()
    };
    SoundSide::new(
        Arc::default(),
        Arc::new(Mutex::new(Some(wants))),
        Arc::default(),
        sink,
        at,
    )
}

/// One somewhere on the network, whose sound goes to `got`.
fn elsewhere(got: &Got) -> Arc<SoundSide> {
    let side = receiver(Whereabouts::default(), written().0);
    side.give(taking(got), false).unwrap();
    Arc::new(side)
}

fn line(sides: Vec<Arc<SoundSide>>) -> Line {
    Line {
        sides: Arc::new(sides),
        cache: Default::default(),
        group: None,
        crew: Crew::new(1, Arc::default()),
    }
}

/// [`line`], its receivers taken in, by `most` threads at most.
fn line_of(sides: Vec<Arc<SoundSide>>, most: usize) -> Line {
    let mut line = line(sides);
    line.crew = Crew::new(most, Arc::default());
    line.crew.take_in(&line.sides);
    line
}

/// A path that takes everything, and `time` for each message.
fn slow(got: &Got, time: Duration) -> SoundWay {
    let got = got.clone();
    SoundWay::Test(Box::new(move |m| {
        std::thread::sleep(time);
        got.lock_ok().push(header(&m).timecode);
        true
    }))
}

/// One somewhere on the network, whose path is `way`.
fn on(way: SoundWay) -> Arc<SoundSide> {
    let side = receiver(Whereabouts::default(), written().0);
    side.give(way, false).unwrap();
    Arc::new(side)
}

/// Waits until `done`, 20 s at most.
fn until(done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn dropped(side: &SoundSide) -> u64 {
    side.client.audio_dropped.load(Ordering::Relaxed)
}

#[test]
fn how_long_sound_waits_can_be_set() {
    let ms = Duration::from_millis;
    assert_eq!(sound_wait_from(None), ms(500));
    assert_eq!(sound_wait_from(Some(" 200 ")), ms(200));
    assert_eq!(sound_wait_from(Some("0")), ms(50));
    assert_eq!(sound_wait_from(Some("99999")), ms(5000));
    assert_eq!(sound_wait_from(Some("long")), ms(500));
}

/// Sound that waits is bounded by its time, not by its blocks: half a second of 32-sample
/// blocks is kept, then the oldest goes, a block for a block; one longer than the bound takes
/// the place of all. A message among the sound stays.
#[test]
fn small_blocks_of_sound_wait_by_their_time() {
    let most = Duration::from_millis(500);
    let len = sound_len(&block(0, 32));
    let mut q = Timed::default();
    for n in 0..750 {
        assert_eq!(q.put(len, n, most), 0, "block {n}");
    }
    let gone: u64 = (750..760).map(|n| q.put(len, n, most)).sum();
    assert!((9..=10).contains(&gone), "{gone}");
    assert_eq!(q.put(Duration::ZERO, -1, most), 0, "a message");
    let left = q.q.len() as u64;
    assert_eq!(q.put(Duration::from_secs(1), 1000, most), left - 1);
    assert_eq!((q.take(), q.take(), q.take()), (Some(-1), Some(1000), None));
    assert_eq!(q.held, Duration::ZERO);
    // What comes back goes before the rest, in its order.
    q.put(len, 3, most);
    q.put_before(vec![(len, 1), (len, 2)]);
    assert_eq!((q.take(), q.take(), q.take()), (Some(1), Some(2), Some(3)));
}

/// A receiver's thread that is busy with a picture, for 30 ms each or for a whole second,
/// takes nothing from its queue meanwhile: every block goes out in the turn it came in, in
/// order, and only pictures are dropped.
#[test]
fn sound_waits_for_no_picture() {
    let got = Got::default();
    let side = elsewhere(&got);
    let mut line = line(vec![side.clone()]);
    let start = Instant::now();
    let picture = |tc: i64| {
        Arc::new(MediaFrame {
            width: 16,
            height: 16,
            planes: vec![Plane {
                width: 16,
                height: 16,
                data: vec![0; 256],
            }]
            .into(),
            timecode: tc,
            ..Default::default()
        })
    };
    let mut skipped = 0;
    for k in 0..300 {
        // (Blocks of 10 ms: a picture every third; one is taken every 30 ms, and none in the
        // second second.)
        let now = start + Duration::from_millis(10 * k as u64);
        if k % 3 == 0 {
            skipped += side.trouble.frames.push(picture(k)).unwrap();
            if !(100..200).contains(&k) {
                side.trouble.frames.recv_timeout(Duration::ZERO);
            }
        }
        line.turn(now, Some(&block(k, 480)), 0);
        assert_eq!(got.lock_ok().last(), Some(&(k * units(480))), "at once");
    }
    assert_eq!(*got.lock_ok(), times(0..300, 480));
    assert_eq!(dropped(&side), 0);
    assert!(skipped > 20, "{skipped}");
}

/// One receiver stops reading its connection: the others get every block as it comes, and it
/// loses none until more waits than may, then the oldest; read again, it goes on in order.
#[test]
fn a_receiver_that_stops_reading_holds_up_nobody() {
    let (slow, got) = (Got::default(), Got::default());
    let (sink, begun, open) = stuck(&slow);
    let behind = Arc::new(receiver(Whereabouts::default(), sink));
    behind.give(SoundWay::Control, false).unwrap();
    let mut line = line(vec![behind.clone(), elsewhere(&got)]);
    let now = Instant::now();
    line.turn(now, Some(&block(0, 480)), 0);
    begun.recv().unwrap();
    // The first is being written; 500 ms have room behind it.
    for k in 1..=50 {
        line.turn(now, Some(&block(k, 480)), 0);
    }
    assert_eq!(dropped(&behind), 0);
    for k in 51..200 {
        line.turn(now, Some(&block(k, 480)), 0);
        assert_eq!(got.lock_ok().len() as i64, k + 1);
    }
    assert_eq!(dropped(&behind), 149);
    assert_eq!(*got.lock_ok(), times(0..200, 480));
    drop(open);
    behind.control().unwrap().idle(Duration::from_secs(10));
    assert_eq!(*slow.lock_ok(), times([0].into_iter().chain(150..200), 480));
}

/// A path taken back while a write on it is under way: the write ends first, and what the
/// path didn't take yet goes on the next one, before what came meanwhile.
#[test]
fn what_a_path_did_not_take_goes_on_the_next() {
    let (old, new) = (Got::default(), Got::default());
    let (sink, begun, open) = stuck(&old);
    let side = Arc::new(receiver(Whereabouts::default(), sink));
    side.give(SoundWay::Control, false).unwrap();
    let mut line = line(vec![side.clone()]);
    let now = Instant::now();
    for k in 0..5 {
        line.turn(now, Some(&block(k, 480)), 0);
    }
    begun.recv().unwrap();
    std::thread::scope(|s| {
        let back = s.spawn(|| side.take_back());
        // (Taken back, but for the write.)
        while side.s.lock_ok().way.is_some() {
            std::thread::yield_now();
        }
        line.turn(now, Some(&block(5, 480)), 0);
        assert!(!back.is_finished(), "the write is under way");
        drop(open);
    });
    assert!(side.needs_path() && !side.needs_path(), "asked once");
    line.turn(now, Some(&block(6, 480)), 0);
    side.give(taking(&new), false).unwrap();
    while line.turn(now, None, 0).is_some() {}
    let (old, new) = (old.lock_ok(), new.lock_ok());
    assert!(!old.is_empty());
    let all: Vec<i64> = old.iter().chain(new.iter()).copied().collect();
    assert_eq!(all, times(0..7, 480), "every block once, in order");
    assert_eq!(dropped(&side), 0);
}

/// The path changes again and again while sound runs: every block goes out exactly once, in
/// order, on the path of its time.
#[test]
fn every_block_goes_out_once_over_path_changes() {
    let got = Got::default();
    let mut side = receiver(Whereabouts::default(), written().0);
    // (However long this machine takes between two paths.)
    side.most = Duration::from_secs(60);
    let side = Arc::new(side);
    side.give(taking(&got), false).unwrap();
    let mut line = line(vec![side.clone()]);
    let now = Instant::now();
    std::thread::scope(|s| {
        s.spawn(|| {
            for _ in 0..100 {
                side.take_back();
                std::thread::yield_now();
                side.give(taking(&got), false).unwrap();
            }
        });
        for k in 0..3000 {
            line.turn(now, Some(&block(k, 32)), 0);
        }
    });
    while line.turn(now, None, 0).is_some() {}
    assert_eq!(*got.lock_ok(), times(0..3000, 32));
    assert_eq!(dropped(&side), 0);
}

/// A path that took long to open goes on with the sound that comes, not with what waited.
#[test]
fn a_late_path_goes_on_from_now() {
    let got = Got::default();
    let side = Arc::new(receiver(Whereabouts::default(), written().0));
    let mut line = line(vec![side.clone()]);
    let now = Instant::now();
    for k in 0..3 {
        line.turn(now, Some(&block(k, 480)), 0);
    }
    assert!(side.needs_path());
    side.give(taking(&got), true).unwrap();
    line.turn(now, Some(&block(3, 480)), 0);
    assert_eq!(*got.lock_ok(), times([3], 480));
    assert_eq!(dropped(&side), 0, "it had no path yet");
}

/// Sound that is lost because a path changes is counted: what waits for longer than sound may,
/// and what is left out after a path that took long.
#[test]
fn sound_lost_at_a_path_change_is_counted() {
    let got = Got::default();
    let side = elsewhere(&got);
    let mut line = line(vec![side.clone()]);
    let now = Instant::now();
    side.take_back();
    for k in 0..60 {
        line.turn(now, Some(&block(k, 480)), 0);
    }
    assert_eq!(dropped(&side), 10, "500 ms have room");
    side.give(taking(&got), true).unwrap();
    line.turn(now, Some(&block(60, 480)), 0);
    assert_eq!(*got.lock_ok(), times([60], 480));
    assert_eq!(dropped(&side), 60);
}

/// The next path takes five seconds to open: the sound goes on over the old one until then, and
/// every block goes out once, on one of them.
#[test]
fn sound_stays_on_the_old_path_until_the_next_is_open() {
    let (old, new) = (Got::default(), Got::default());
    let out = Arc::new(SoundOut::default());
    let side = Arc::new(receiver(Whereabouts::default(), written().0));
    let member = out.join(side.clone());
    member.give(taking(&old), false).unwrap();
    let mut line = line(vec![side.clone()]);
    let start = Instant::now();
    let at = |k: i64| start + Duration::from_millis(10 * k as u64);
    let mut change = member.change(true, start);
    for k in 0..500 {
        line.turn(at(k), Some(&block(k, 480)), 0);
        assert_eq!(old.lock_ok().len() as i64, k + 1, "at once");
    }
    assert!(change.opened(at(500)), "the pictures go on from the newest");
    line.turn(at(500), Some(&block(500, 480)), 0);
    change.give(taking(&new)).unwrap();
    line.turn(at(501), Some(&block(501, 480)), 0);
    assert_eq!(*old.lock_ok(), times(0..500, 480));
    assert_eq!(*new.lock_ok(), times(500..502, 480));
    assert_eq!(dropped(&side), 0);
}

/// The next path never opens (nobody answers the probes): the sound goes on over the old one
/// all the while, then over the control connection, which is always there.
#[test]
fn sound_goes_on_while_a_path_never_opens() {
    let old = Got::default();
    let (sink, control) = written();
    let out = Arc::new(SoundOut::default());
    let side = Arc::new(receiver(Whereabouts::default(), sink));
    let member = out.join(side.clone());
    member.give(taking(&old), false).unwrap();
    let mut line = line(vec![side.clone()]);
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = silent.local_addr().unwrap();
    let wants = Wants {
        udp: Some(((to.port(), 1), (to.port(), 2))),
        ..Default::default()
    };
    let mut change = member.change(true, Instant::now());
    let mut k = 0;
    let (path, way) = std::thread::scope(|s| {
        let opening = s.spawn(|| open_path(to.ip(), &wants, &side.client));
        while !opening.is_finished() {
            line.turn(Instant::now(), Some(&block(k, 480)), 0);
            k += 1;
            assert_eq!(old.lock_ok().len() as i64, k, "at once");
            std::thread::sleep(Duration::from_millis(1));
        }
        opening.join().unwrap().unwrap()
    });
    assert!(matches!((&path, &way), (Path::Inline, SoundWay::Control)));
    assert!(change.opened(Instant::now()));
    change.give(way).unwrap();
    line.turn(Instant::now(), Some(&block(k, 480)), 0);
    side.control().unwrap().idle(Duration::from_secs(10));
    let last: Vec<i64> = (control.lock_ok().iter())
        .map(|m| header(m).timecode)
        .collect();
    assert_eq!(*old.lock_ok(), times(0..k, 480));
    assert_eq!(last, times([k], 480));
    assert_eq!(dropped(&side), 0);
}

/// The old path fails while the next is opened (the receiver closed it): that ends no session,
/// and what the old one didn't take goes on the next.
#[test]
fn an_old_path_may_fail_while_the_next_is_opened() {
    let new = Got::default();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = l.local_addr().unwrap();
    let pair = [(); 2].map(|()| TcpStream::connect(to).unwrap());
    // (Taken and closed at once.)
    drop([l.accept().unwrap(), l.accept().unwrap()]);
    let out = Arc::new(SoundOut::default());
    let side = Arc::new(receiver(Whereabouts::default(), written().0));
    let member = out.join(side.clone());
    member.give(SoundWay::Tcp(pair), false).unwrap();
    let mut line = line(vec![side.clone()]);
    let now = Instant::now();
    let mut change = member.change(true, now);
    let end = now + Duration::from_secs(10);
    let mut k = 0;
    while side.path_failed().is_none() && Instant::now() < end {
        line.turn(now, Some(&block(k, 32)), 0);
        k += 1;
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(side.path_failed().is_some());
    let more = k + 10;
    // (Told just before the writer has stopped.)
    while !matches!(&side.s.lock_ok().way, Some(w) if !w.takes()) && Instant::now() < end {
        std::thread::yield_now();
    }
    for k in k..more {
        line.turn(now, Some(&block(k, 32)), 0);
    }
    change.opened(now);
    change.give(taking(&new)).unwrap();
    while line.turn(now, None, 0).is_some() {}
    assert_eq!((side.path_failed(), side.failed()), (None, None));
    let new = new.lock_ok();
    assert!(new.ends_with(&times(k..more, 32)), "{new:?}");
}

/// A receiver leaves the multicast stream: what goes out there until the end it has from there,
/// also while others stay on the stream, and only what comes after goes on the next path.
#[test]
fn leaving_multicast_brings_each_block_once() {
    let got = Got::default();
    let there = UdpSocket::bind("127.0.0.1:0").unwrap();
    let out = Arc::new(SoundOut::default());
    let side = Arc::new(receiver(Whereabouts::default(), written().0));
    let member = out.join(side.clone());
    member.give(SoundWay::Multicast, false).unwrap();
    let mut line = line(vec![side.clone()]);
    let sent = Arc::new(McSent::default());
    let demand = Arc::new(BoostMutex::new((1, 0)));
    line.group = Some(GroupSound {
        sock: UdpSocket::bind("127.0.0.1:0").unwrap(),
        to: there.local_addr().unwrap(),
        id: 1,
        seq: 0,
        packets: Default::default(),
        group: None,
        sent: sent.clone(),
        demand: demand.clone(),
        wants: Wants {
            audio: true,
            plain: true,
            ..Default::default()
        },
    });
    let now = Instant::now();
    let mut change = member.change(true, now);
    line.turn(now, Some(&block(0, 480)), 0);
    change.opened(now);
    line.turn(now, Some(&block(1, 480)), 0);
    *demand.lock_ok() = (0, 0);
    line.turn(now, Some(&block(2, 480)), 0);
    change.give(taking(&got)).unwrap();
    line.turn(now, Some(&block(3, 480)), 0);
    assert_eq!(sent.so_far(2)[0], 2, "on the stream");
    assert_eq!(*got.lock_ok(), times([2, 3], 480));
    assert_eq!(dropped(&side), 0);
}

/// The path changes while sound still waits on the control connection, and behind it the
/// message that hands the receiver over to the rings: that names the last block before it, so
/// both are written there, in order. Nothing old goes on the next path, also not when the
/// receiver gives the rings up again later.
#[test]
fn what_a_hand_over_names_is_written_before_it() {
    let new = Got::default();
    let said: Arc<Mutex<Vec<String>>> = Arc::default();
    let ((begins, begun), (open, gate)) = (mpsc::channel(), mpsc::channel::<()>());
    let into = said.clone();
    let sink: Sink = Box::new(move |m: &[u8]| {
        let _ = begins.send(());
        let _ = gate.recv();
        let (f, _) = Frame::decode(m, &Default::default()).unwrap().unwrap();
        into.lock_ok().push(if f.kind == kind::AUDIO {
            header(m).timecode.to_string()
        } else {
            parse_element(f.text_payload().unwrap()).unwrap().name
        });
        Ok(())
    });
    let at = Whereabouts {
        this_machine: true,
        ..Default::default()
    };
    let side = Arc::new(receiver(at, sink));
    let client = side.client.clone();
    *client.ext.lock_ok() = crate::ext::Active::negotiate(Some("machine/2"));
    side.give(SoundWay::Control, false).unwrap();
    let mut line = line(vec![side.clone()]);
    let cache = line.cache.clone();
    let rings = &cache.machine;
    let _use = RingUse::new(rings, false);
    let now = Instant::now();
    line.turn(now, Some(&block(0, 480)), 0);
    begun.recv().unwrap();
    line.turn(now, Some(&block(1, 480)), 0);
    rings.ready_sound();
    let (generation, offer) = rings.offer().expect("shared memory");
    assert!(side.offer(generation, &offer));
    line.turn(now, Some(&block(2, 480)), 0);
    client.machine_ok.store(generation, Ordering::Relaxed);
    line.turn(now, Some(&block(3, 480)), 0);
    assert_eq!(side.s.lock_ok().switched, Some(generation));
    std::thread::scope(|s| {
        let back = s.spawn(|| side.take_back());
        while side.s.lock_ok().way.is_some() {
            std::thread::yield_now();
        }
        line.turn(now, Some(&block(4, 480)), 0);
        assert!(!back.is_finished(), "the hand-over isn't written");
        drop(open);
    });
    assert!(side.s.lock_ok().kept.is_empty());
    let t = |k: i64| (k * units(480)).to_string();
    let (offered, from) = ("x_idn_machine".to_owned(), "x_idn_machine_from".to_owned());
    assert_eq!(*said.lock_ok(), [t(0), t(1), offered, t(2), from]);
    side.give(taking(&new), false).unwrap();
    line.turn(now, Some(&block(5, 480)), 0);
    assert!(new.lock_ok().is_empty(), "from the ring");
    client.machine_refused.store(true, Ordering::Relaxed);
    line.turn(now, Some(&block(6, 480)), 0);
    assert_eq!(*new.lock_ok(), times([6], 480));
    assert_eq!(dropped(&side), 0);
}

/// A receiver on this machine takes the rings while sound runs, refuses them, and takes them
/// again (§E.26): each block goes one way only, the hand-over names the first one in the ring
/// and the last one on the connection, and the blocks in the ring aren't joined, whatever the
/// receiver asks.
#[test]
fn sound_moves_to_the_rings_and_back_without_a_gap() {
    let got = Got::default();
    let (sink, control) = written();
    let at = Whereabouts {
        this_machine: true,
        ..Default::default()
    };
    let side = Arc::new(receiver(at, sink));
    let client = side.client.clone();
    *client.ext.lock_ok() = crate::ext::Active::negotiate(Some("machine/2"));
    side.give(taking(&got), false).unwrap();
    let mut line = line(vec![side.clone()]);
    let cache = line.cache.clone();
    let rings = &cache.machine;
    let _use = RingUse::new(rings, false);
    let now = Instant::now();
    let mut send = |k: i64| {
        line.turn(now, Some(&block(k, 480)), 0);
    };
    send(0);
    send(1);
    assert!(rings.sound_wanted(), "asked for, not made on this thread");
    rings.ready_sound();
    let (generation, offer) = rings.offer().expect("shared memory");
    assert!(offer.contains("audio_ring"), "{offer}");
    assert!(side.offer(generation, &offer));
    send(2);
    // It says yes. (From here on it would have 20 ms joined on the connection.)
    side.wants.lock_ok().as_mut().unwrap().audio_ms = Some(20);
    client.machine_ok.store(generation, Ordering::Relaxed);
    send(3);
    send(4);
    assert_eq!(*got.lock_ok(), times(0..3, 480));
    // It refuses them, then takes them again.
    side.wants.lock_ok().as_mut().unwrap().audio_ms = None;
    client.machine_refused.store(true, Ordering::Relaxed);
    send(5);
    client.machine_refused.store(false, Ordering::Relaxed);
    send(6);
    send(7);
    send(8);
    // (6 came before it was known as one that takes them.)
    assert_eq!(*got.lock_ok(), times([0, 1, 2, 5, 6], 480));
    // What it was told, and what is in the ring there.
    side.control().unwrap().idle(Duration::from_secs(10));
    let told: Vec<_> = control
        .lock_ok()
        .iter()
        .map(|m| {
            let (f, _) = Frame::decode(m, &Default::default()).unwrap().unwrap();
            parse_element(f.text_payload().unwrap()).unwrap()
        })
        .filter(|e| e.name == "x_idn_machine_from")
        .map(|e| {
            let n = |k: &str| e.attr(k).unwrap().parse::<i64>().unwrap();
            assert_eq!(n("gen") as u64, generation);
            (n("sound") as u64, n("sound_after"))
        })
        .collect();
    let ring = rings.rings.lock_ok().sound.clone().unwrap();
    let there = |seq: u64| crate::machine::get_sound(&ring, seq).unwrap().timecode;
    assert_eq!(told.len(), 2);
    for (&(seq, after), (first, last)) in told.iter().zip([(3, 2), (7, 6)]) {
        assert_eq!(after, last * units(480));
        assert_eq!(there(seq), first * units(480));
        assert_eq!(there(seq + 1), (first + 1) * units(480));
    }
    assert_eq!(dropped(&side), 0);
}

/// Lossless sound goes on the connection only to a receiver that asked for it: one that joins
/// as such a one leaves gets the very block just coded for that one in the standard form, and
/// so do both side by side, whoever comes first.
#[test]
fn lossless_sound_goes_only_to_those_that_asked() {
    use crate::media::{AudioHeader, FOURCC_IDF3};
    type Kinds = Arc<Mutex<Vec<[u8; 4]>>>;
    let joins = |lossless: bool| -> (Arc<SoundSide>, Kinds) {
        let side = receiver(Whereabouts::default(), written().0);
        side.wants.lock_ok().as_mut().unwrap().audio_f32 = lossless;
        *side.client.ext.lock_ok() = crate::ext::Active::negotiate(Some("audio-f32/1"));
        let kinds = Kinds::default();
        let into = kinds.clone();
        let way = SoundWay::Test(Box::new(move |m| {
            into.lock_ok().push(header(&m).fourcc);
            true
        }));
        side.give(way, false).unwrap();
        (Arc::new(side), kinds)
    };
    let (leaves, had) = joins(true);
    let mut line = line(vec![leaves.clone()]);
    let now = Instant::now();
    let last = block(0, 480);
    line.turn(now, Some(&last), 0);
    leaves.end();
    let (plain, got) = joins(false);
    line.sides = Arc::new(vec![leaves, plain.clone()]);
    line.turn(now, Some(&last), 0);
    assert_eq!(*had.lock_ok(), [FOURCC_IDF3]);
    assert_eq!(*got.lock_ok(), [AudioHeader::FOWT]);
    let (asks, has) = joins(true);
    line.sides = Arc::new(vec![asks.clone(), plain.clone()]);
    line.turn(now, Some(&block(1, 480)), 0);
    line.sides = Arc::new(vec![plain, asks]);
    line.turn(now, Some(&block(2, 480)), 0);
    assert_eq!(*has.lock_ok(), [FOURCC_IDF3; 2]);
    assert_eq!(*got.lock_ok(), [AudioHeader::FOWT; 3]);
}

/// A receiver on this machine that joins while the rings are there from the one before it, and
/// takes them before its first block: that block is in the ring, and nothing goes over the
/// connection. It is told where the ring's sound starts, and of none before it.
#[test]
fn the_first_block_can_be_in_the_rings() {
    let joins = |got: &Got, sink: Sink| {
        let at = Whereabouts {
            this_machine: true,
            ..Default::default()
        };
        let side = Arc::new(receiver(at, sink));
        *side.client.ext.lock_ok() = crate::ext::Active::negotiate(Some("machine/2"));
        side.give(taking(got), false).unwrap();
        side
    };
    let before = joins(&Got::default(), written().0);
    let mut line = line(vec![before.clone()]);
    let cache = line.cache.clone();
    let rings = &cache.machine;
    let _use = RingUse::new(rings, false);
    let now = Instant::now();
    line.turn(now, Some(&block(0, 480)), 0);
    line.turn(now, Some(&block(1, 480)), 0);
    rings.ready_sound();
    let (generation, offer) = rings.offer().expect("shared memory");
    before.end();
    let got = Got::default();
    let (sink, control) = written();
    let side = joins(&got, sink);
    line.sides = Arc::new(vec![side.clone()]);
    // (Its path was just given: a turn without a block.)
    line.turn(now, None, 0);
    assert!(side.offer(generation, &offer));
    side.client.machine_ok.store(generation, Ordering::Relaxed);
    line.turn(now, Some(&block(2, 480)), 0);
    assert!(got.lock_ok().is_empty(), "over the connection");
    side.control().unwrap().idle(Duration::from_secs(10));
    let said: Vec<_> = control
        .lock_ok()
        .iter()
        .map(|m| {
            let (f, _) = Frame::decode(m, &Default::default()).unwrap().unwrap();
            parse_element(f.text_payload().unwrap()).unwrap()
        })
        .filter(|e| e.name == "x_idn_machine_from")
        .collect();
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].attr("sound_after"), None);
    let seq = said[0].attr("sound").unwrap().parse::<u64>().unwrap();
    let ring = rings.rings.lock_ok().sound.clone().unwrap();
    let first = crate::machine::get_sound(&ring, seq).unwrap();
    assert_eq!(first.timecode, 2 * units(480));
}

/// Sound is joined for a receiver on a slow path, or that asks; what is held goes on its own
/// once no more comes.
#[test]
fn sound_is_joined_for_a_slow_path() {
    assert_eq!((bundle_ms(0, false), bundle_ms(10, false)), (0, 10));
    assert_eq!(
        (bundle_ms(0, true), bundle_ms(10, true)),
        (SLOW_PATH_MS, 10)
    );
    let got = Got::default();
    let at = Whereabouts {
        slow_path: true,
        ..Default::default()
    };
    let side = Arc::new(receiver(at, written().0));
    side.give(taking(&got), false).unwrap();
    let mut line = line(vec![side]);
    let now = Instant::now();
    // 5 ms are 240 samples: eight blocks of 32.
    for k in 0..18 {
        line.turn(now, Some(&block(k, 32)), 0);
    }
    assert_eq!(*got.lock_ok(), times([0, 8], 32));
    let due = line.turn(now, None, 0).expect("two blocks are held");
    assert_eq!(line.turn(now + due, None, 0), None);
    assert_eq!(*got.lock_ok(), times([0, 8, 16], 32));
}

/// A file's own AAC goes to a receiver that takes it only while that gets compressed video
/// (§E.19.2): float sound otherwise.
#[test]
fn aac_goes_with_compressed_video_only() {
    let kinds: Arc<Mutex<Vec<[u8; 4]>>> = Arc::default();
    let side = Arc::new(receiver(Whereabouts::default(), written().0));
    side.wants.lock_ok().as_mut().unwrap().aac = true;
    let into = kinds.clone();
    let way = SoundWay::Test(Box::new(move |m| {
        into.lock_ok().push(header(&m).fourcc);
        true
    }));
    side.give(way, false).unwrap();
    let mut line = line(vec![side.clone()]);
    let coded = crate::codec::CodedAudio {
        data: vec![1; 16],
        config: vec![0x11, 0x90],
        samples: 1024,
        channels: 2,
        sample_rate: 48_000,
    };
    line.cache.sound.keep_coded(7, coded);
    let mut f = Arc::try_unwrap(block(0, 1024)).ok().unwrap();
    f.content_id = Some(7);
    let f = Arc::new(f);
    for on in [false, true, false] {
        side.client.coded.store(on, Ordering::Relaxed);
        line.turn(Instant::now(), Some(&f), 0);
    }
    let kinds = kinds.lock_ok();
    assert_eq!(kinds[1], crate::hx::FOURCC_AAC);
    assert!(kinds[0] != kinds[1] && kinds[0] == kinds[2]);
}

/// A connection that fails is told to the session, once, and takes nothing more; the others
/// go on.
#[test]
fn a_failed_connection_ends_its_own_session_only() {
    let got = Got::default();
    let sink: Sink = Box::new(|_: &[u8]| Err(io::Error::other("gone")));
    let failing = Arc::new(receiver(Whereabouts::default(), sink));
    failing.give(SoundWay::Control, false).unwrap();
    let mut line = line(vec![failing.clone(), elsewhere(&got)]);
    line.turn(Instant::now(), Some(&block(0, 480)), 0);
    failing.control().unwrap().idle(Duration::from_secs(10));
    // (Said just after the write ended.)
    let end = Instant::now() + Duration::from_secs(10);
    while failing.failed().is_none() && Instant::now() < end {
        std::thread::yield_now();
    }
    assert_eq!(failing.failed().as_deref(), Some("gone"));
    line.turn(Instant::now(), Some(&block(1, 480)), 0);
    assert_eq!(*got.lock_ok(), times(0..2, 480));
}

/// The thread itself: blocks handed over by another go to a receiver that joins and leaves,
/// each once and in order, and it ends when told.
#[test]
fn the_thread_sends_what_is_handed_over() {
    let out = Arc::new(SoundOut::default());
    // (Without its thread, as on a routing source: nothing is kept.)
    out.push(block(0, 32));
    assert!(out.waiting.lock_ok().blocks.is_empty());
    out.start("out", Arc::default(), None).unwrap();
    let got = Got::default();
    let side = Arc::new(receiver(Whereabouts::default(), written().0));
    let member = out.join(side.clone());
    member.give(taking(&got), false).unwrap();
    for k in 0..200 {
        out.push(block(k, 32));
    }
    let end = Instant::now() + Duration::from_secs(10);
    while got.lock_ok().len() < 200 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(*got.lock_ok(), times(0..200, 32));
    drop(member);
    assert!(out.members.lock_ok().is_empty());
    assert!(side.s.lock_ok().ended);
    out.stop();
    assert!(out.worker.lock_ok().is_none());
}

/// A turn that takes longer than its block plays counts as late, one that takes as long or
/// less doesn't; the longest stays, whatever comes after it.
#[test]
fn turns_longer_than_their_block_are_counted() {
    let us = Duration::from_micros;
    let turns = Turns::default();
    let note = |took, len| turns.note(took, len, &AtomicBool::new(false));
    assert_eq!(turns.seen(), (0, Duration::ZERO));
    // 48 samples at 48 kHz play for 1 ms, 480 for 10 ms.
    let (short, long) = (sound_len(&block(0, 48)), sound_len(&block(0, 480)));
    note(us(300), short);
    note(us(1000), short);
    assert_eq!(turns.seen(), (0, us(1000)));
    note(us(1001), short);
    assert_eq!(turns.seen(), (1, us(1001)));
    // In time for a longer block, and the longest so far.
    note(us(4000), long);
    assert_eq!(turns.seen(), (1, us(4000)));
    note(us(2000), short);
    note(us(50), long);
    assert_eq!(turns.seen(), (2, us(4000)));
    // No sound in it: not a turn of the sound's.
    note(us(9000), Duration::ZERO);
    assert_eq!(turns.seen(), (2, us(4000)));
    // Late with two threads: one late block, as long as the slower took.
    let late = AtomicBool::new(false);
    turns.note(us(5000), short, &late);
    turns.note(us(6000), short, &late);
    assert_eq!(turns.seen(), (3, us(6000)));
}

/// An encrypted multicast group changes its key by the sound's thread, also while no picture
/// and no sound comes (§E.17.5).
#[test]
fn the_groups_key_changes_without_pictures() {
    let cfg = crate::mcast::McConfig {
        key_interval: Duration::ZERO,
        ..Default::default()
    };
    let group = crate::mcast::Group::new(cfg);
    let before = group.version();
    let mut line = line(Vec::new());
    line.group = Some(GroupSound {
        sock: UdpSocket::bind("127.0.0.1:0").unwrap(),
        to: SocketAddr::from(([127, 0, 0, 1], 9)),
        id: 1,
        seq: 0,
        packets: Default::default(),
        group: Some(group.clone()),
        sent: Default::default(),
        demand: Default::default(),
        wants: Default::default(),
    });
    assert_eq!(line.turn(Instant::now(), None, 0), Some(GROUP_LOOK));
    assert_ne!(group.version(), before);
}

/// A small block over UDP is two datagrams for a receiver that takes the short form (§E.33), the
/// pictures' half of the path in that form too, and the sixteen of §6.3.3 for any other, byte
/// for byte.
#[test]
fn a_block_over_udp_is_short_for_who_takes_it() {
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let to = sock.local_addr().unwrap();
    // The next `n` media packets, the probes before them answered.
    let media = |n: usize| -> Vec<Vec<u8>> {
        let (mut got, mut b) = (Vec::new(), [0u8; udp::MAX_PACKET]);
        while got.len() < n {
            let (len, from) = sock.recv_from(&mut b).unwrap();
            if udp::is_probe(&b[..len], &[1, 2]) {
                let p: [u8; 7] = b[..len].try_into().unwrap();
                sock.send_to(&udp::probe_reply(&p), from).unwrap();
            } else {
                got.push(b[..len].to_vec());
            }
        }
        got
    };
    let m = vec![7u8; 240];
    let (mut a, mut b) = (0, 0);
    let short = udp::packetize_short(&m, 2, &mut a, udp::NDI_DATA_PACKET);
    let ndi = udp::packetize(&m, 2, &mut b);
    assert_eq!((short.len(), ndi.len()), (2, 16));
    for (udp_short, form, want) in [
        (true, udp::Form::Short(udp::NDI_DATA_PACKET), short),
        (false, udp::Form::Ndi, ndi),
    ] {
        let wants = Wants {
            udp: Some(((to.port(), 1), (to.port(), 2))),
            udp_short,
            ..Default::default()
        };
        std::thread::scope(|s| {
            s.spawn(|| {
                let (path, way) = open_path(to.ip(), &wants, &Arc::default()).unwrap();
                assert!(matches!(path, Path::Udp { form: f, .. } if f == form));
                let SoundWay::Udp(mut sound) = way else {
                    panic!("not on UDP");
                };
                assert!(sound.send(&m, Instant::now()).unwrap());
            });
            assert_eq!(media(want.len()), want);
        });
    }
}

#[test]
fn how_many_threads_send_sound_can_be_set() {
    let of = |said, cores| crew::sound_threads_from(said, cores);
    // Half the cores, up to 8.
    assert_eq!([1, 2, 4, 12, 64].map(|c| of(None, c)), [1, 1, 2, 6, 8]);
    assert_eq!((of(Some(" 3 "), 64), of(Some("1"), 64)), (3, 1));
    assert_eq!((of(Some("0"), 64), of(Some("999"), 4)), (1, 32));
    assert_eq!(of(Some("many"), 8), 4);
}

/// More threads at once where one is busy for over half its blocks' time, as many as the whole
/// needs; one fewer only after ten looks at which the others would have had time enough.
#[test]
fn threads_follow_what_was_measured() {
    let mut calm = 0;
    let mut of = |loads: &[f64], most| {
        let alone = vec![false; loads.len()];
        crew::threads(loads, &alone, most, &mut calm)
    };
    assert_eq!(of(&[0.5], 8), 1);
    assert_eq!(of(&[0.6], 8), 2);
    assert_eq!(of(&[1.9], 8), 5);
    assert_eq!(of(&[9.0], 8), 8);
    assert_eq!(of(&[0.9; 8], 8), 8);
    assert_eq!(of(&[0.9], 1), 1);
    // (Not wanted back at once: between the two bounds nothing changes.)
    for _ in 0..30 {
        assert_eq!(of(&[0.2, 0.2], 8), 2);
    }
    for _ in 0..9 {
        assert_eq!(of(&[0.1, 0.1], 8), 2);
    }
    assert_eq!(of(&[0.2, 0.2], 8), 2);
    for _ in 0..9 {
        assert_eq!(of(&[0.1, 0.1], 8), 2);
    }
    assert_eq!(of(&[0.1, 0.1], 8), 1);
}

/// One receiver that keeps a thread busy for over half its blocks' time by itself makes no more
/// threads, at no look: none could take anything from it. The others are judged without it.
#[test]
fn one_costly_receiver_makes_no_more_threads() {
    // (Receivers' costs, and what the thread does besides.)
    assert!(crew::alone(&[0.9], 0.01) && crew::alone(&[0.0, 0.9], 0.0));
    assert!(crew::alone(&[], 0.9), "nobody to give away");
    assert!(!crew::alone(&[0.9, 0.1], 0.0));
    assert!(!crew::alone(&[0.4], 0.3), "its own work is the reason");
    let mut calm = 0;
    for _ in 0..30 {
        assert_eq!(crew::threads(&[0.9], &[true], 8, &mut calm), 1);
        let (loads, alone) = ([0.2, 0.9], [false, true]);
        assert_eq!(crew::threads(&loads, &alone, 8, &mut calm), 2);
    }
    // Another has too much to do, by several: as many more as those need.
    let (loads, alone) = ([0.9, 0.7], [true, false]);
    assert_eq!(crew::threads(&loads, &alone, 8, &mut calm), 3);
    // The threads beside it go once they aren't needed.
    let (loads, alone) = ([0.1, 0.9, 0.1], [false, true, false]);
    for _ in 0..9 {
        assert_eq!(crew::threads(&loads, &alone, 8, &mut calm), 3);
    }
    assert_eq!(crew::threads(&loads, &alone, 8, &mut calm), 2);
}

/// What a receiver costs goes by the blocks its own thread sent: one that is behind sent fewer,
/// and its receivers cost the more.
#[test]
fn a_receivers_cost_goes_by_its_own_thread() {
    let ms = Duration::from_millis;
    let sides = [(); 3].map(|()| elsewhere(&Got::default()));
    for side in &sides {
        side.spent.store(300_000_000, Ordering::Relaxed);
    }
    let [a, b, c] = sides;
    let shares = [Arc::new(vec![a]), Arc::new(vec![b, c])];
    let costs = crew::costs(&shares, &[ms(1000), ms(500)]);
    assert_eq!(costs, [vec![0.3], vec![0.6, 0.6]]);
    // Counted once.
    let costs = crew::costs(&shares, &[ms(1000), ms(500)]);
    assert_eq!(costs, [vec![0.0], vec![0.0, 0.0]]);
}

/// As few receivers change threads as it takes for all threads to have about as much to do.
#[test]
fn receivers_are_shared_out_evenly() {
    let of = |v: &[Vec<(f64, u32)>]| -> Vec<Vec<u32>> {
        (v.iter())
            .map(|v| v.iter().map(|(_, x)| *x).collect())
            .collect()
    };
    let mut all = vec![(0..4).map(|i| (0.2, i)).collect::<Vec<_>>(), Vec::new()];
    assert!(crew::even_out(&mut all, 0.0, 0.0));
    assert_eq!(of(&all).iter().map(Vec::len).collect::<Vec<_>>(), [2, 2]);
    assert!(!crew::even_out(&mut all, 0.0, 0.0), "they are");
    // What the first thread does besides counts.
    assert!(crew::even_out(&mut all, 0.4, 0.0));
    assert_eq!(of(&all).iter().map(Vec::len).collect::<Vec<_>>(), [1, 3]);
    // Near enough, and one that no change of threads makes better.
    let mut near = vec![vec![(0.1, 0), (0.1, 1), (0.1, 2)], vec![(0.1, 3), (0.1, 4)]];
    assert!(!crew::even_out(&mut near, 0.0, 0.15));
    let mut one = vec![vec![(0.9, 0)], Vec::new()];
    assert!(!crew::even_out(&mut one, 0.0, 0.0));
    // The next fullest gives some of its own where the fullest can't.
    let mut two = vec![vec![(0.9, 0)], vec![(0.3, 1), (0.3, 2)], Vec::new()];
    assert!(crew::even_out(&mut two, 0.0, 0.0));
    assert_eq!(of(&two), [vec![0], vec![2], vec![1]]);
}

/// Eight receivers whose sends take longer together than a block plays: they go to further
/// threads, and every one gets every block, in order.
#[test]
fn receivers_go_to_further_threads() {
    let out = Arc::new(SoundOut::default());
    out.start_with("out", Arc::default(), None, 8).unwrap();
    let gots: Vec<Got> = (0..8).map(|_| Got::default()).collect();
    let members: Vec<SoundMember> = (gots.iter())
        .map(|got| {
            let side = Arc::new(receiver(Whereabouts::default(), written().0));
            let member = out.join(side);
            member
                .give(slow(got, Duration::from_millis(2)), false)
                .unwrap();
            member
        })
        .collect();
    let start = Instant::now();
    for k in 0..200 {
        let at = start + Duration::from_millis(10 * k as u64);
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
        out.push(block(k, 480));
    }
    until(|| gots.iter().all(|g| g.lock_ok().len() >= 200));
    assert!(out.threads() > 1, "{}", out.threads());
    for (got, member) in gots.iter().zip(&members) {
        assert_eq!(*got.lock_ok(), times(0..200, 480));
        assert_eq!(dropped(member), 0);
    }
    out.stop();
}

/// Receivers change threads again and again while those have blocks left for them, one joins and
/// one leaves: each gets every block of its time once, in order.
#[test]
fn a_change_of_threads_loses_and_repeats_nothing() {
    let pace = Duration::from_micros(50);
    let mut gots: Vec<Got> = (0..6).map(|_| Got::default()).collect();
    let mut sides: Vec<_> = gots.iter().map(|g| on(slow(g, pace))).collect();
    let mut line = line_of(sides.clone(), 3);
    let cache = line.cache.clone();
    let now = Instant::now();
    let mut most = 0;
    for k in 0..600i64 {
        if k == 300 {
            gots.push(Got::default());
            sides.push(on(slow(&gots[6], pace)));
            line.sides = Arc::new(sides.clone());
            line.crew.take_in(&line.sides);
        }
        if k == 400 {
            sides[0].end();
            line.sides = Arc::new(sides[1..].to_vec());
            line.crew.take_in(&line.sides);
        }
        line.turn(now, Some(&block(k, 32)), 0);
        if k % 7 == 0 {
            // (Made-up costs, others each time: others move.)
            let costs: Vec<Vec<f64>> = (line.crew.shares.iter().enumerate())
                .map(|(i, v)| {
                    let cost = |j: usize| 1.0 + ((k as usize / 7 + i + j) % 3) as f64;
                    (0..v.len()).map(cost).collect()
                })
                .collect();
            let n = [2, 3, 3, 1][k as usize / 7 % 4];
            line.crew.share_out(&cache, n, &costs, 0.0, 0.0);
            most = most.max(line.crew.threads());
        }
    }
    line.crew.look();
    while line.turn(now, None, 0).is_some() {}
    let want = |i: usize| times(if i == 6 { 300..600 } else { 0..600 }, 32);
    until(|| (1..7).all(|i| gots[i].lock_ok().len() >= want(i).len()));
    assert_eq!(most, 3);
    for (i, (got, side)) in gots.iter().zip(&sides).enumerate().skip(1) {
        assert_eq!(*got.lock_ok(), want(i), "receiver {i}");
        assert_eq!(dropped(side), 0);
    }
    let left = gots[0].lock_ok();
    assert!(left.len() <= 400);
    assert_eq!(*left, times(0..left.len() as i64, 32));
}

/// A thread that is held up holds up its own receivers only: the other's get every block in its
/// turn. What goes lost there is counted, for its receivers and for the output.
#[test]
fn a_thread_that_is_held_up_holds_up_no_other() {
    let (held, got) = (Got::default(), Got::default());
    let (open, gate) = mpsc::channel::<()>();
    let into = held.clone();
    let stuck = on(SoundWay::Test(Box::new(move |m| {
        let _ = gate.recv();
        into.lock_ok().push(header(&m).timecode);
        true
    })));
    let mut line = line_of(vec![stuck.clone(), elsewhere(&got)], 2);
    let cache = line.cache.clone();
    assert!(line.crew.share_out(&cache, 2, &[vec![1.0; 2]], 0.0, 0.0));
    assert_eq!(stuck.s.lock_ok().thread, 1);
    let now = Instant::now();
    for k in 0..100 {
        line.turn(now, Some(&block(k, 480)), 0);
        assert_eq!(got.lock_ok().len() as i64, k + 1, "at once");
    }
    drop(open);
    until(|| held.lock_ok().len() as u64 + dropped(&stuck) >= 100);
    let lost = dropped(&stuck);
    assert!(lost >= 40, "500 ms have room: {lost}");
    assert_eq!(held.lock_ok().len() as u64 + lost, 100);
    assert!(held.lock_ok().is_sorted());
    line.turn(now, Some(&block(100, 480)), 0);
    assert_eq!(line.crew.left_out(), lost);
    assert_eq!(*got.lock_ok(), times(0..101, 480));
}

/// A receiver of a further thread gets what was kept for it as soon as its path is open, also
/// when no more sound comes.
#[test]
fn a_further_thread_sends_what_is_kept_without_a_block() {
    let (one, two) = (Got::default(), Got::default());
    let side = elsewhere(&one);
    let mut line = line_of(vec![side.clone(), elsewhere(&two)], 2);
    let cache = line.cache.clone();
    assert!(line.crew.share_out(&cache, 2, &[vec![1.0; 2]], 0.0, 0.0));
    assert_eq!(side.s.lock_ok().thread, 1);
    side.take_back();
    let now = Instant::now();
    for k in 0..5 {
        line.turn(now, Some(&block(k, 480)), 0);
    }
    until(|| side.s.lock_ok().kept.len() == 5);
    assert!(one.lock_ok().is_empty());
    side.give(taking(&one), false).unwrap();
    line.crew.look();
    until(|| one.lock_ok().len() == 5);
    assert_eq!(*one.lock_ok(), times(0..5, 480));
}

/// One thread that may have no help and has too much to do: every block that doesn't go out is
/// counted, for the receiver and in the output's totals.
#[test]
fn blocks_that_cannot_be_sent_in_time_are_counted() {
    let out = Arc::new(SoundOut::default());
    out.start_with("out", Arc::default(), None, 1).unwrap();
    let got = Got::default();
    let side = Arc::new(receiver(Whereabouts::default(), written().0));
    let member = out.join(side.clone());
    member
        .give(slow(&got, Duration::from_millis(3)), false)
        .unwrap();
    for k in 0..200 {
        out.push(block(k, 480));
    }
    until(|| got.lock_ok().last() == Some(&(199 * units(480))));
    let lost = dropped(&side);
    assert!(lost > 0);
    assert_eq!(got.lock_ok().len() as u64 + lost, 200);
    let all = &side.client.totals.audio_dropped;
    assert_eq!(all.load(Ordering::Relaxed), lost);
    assert!(got.lock_ok().is_sorted());
    assert_eq!(out.threads(), 1);
    out.stop();
}

/// Blocks that wait for a thread for a second without ever being nearly gone are late for good:
/// all but the newest go, and count. A burst that is worked off stays whole.
#[test]
fn sound_does_not_stay_late() {
    let ms = Duration::from_millis;
    let now = Instant::now();
    let mut q = Handed::default();
    for k in 0..30 {
        q.put(ms(10), k);
    }
    assert_eq!(q.take(now), (Some(0), 0, ms(290)));
    assert_eq!(q.take(now + ms(500)), (Some(1), 0, ms(280)));
    assert_eq!(q.take(now + ms(1000)), (Some(29), 27, ms(0)));
    for k in 0..30 {
        q.put(ms(10), k);
    }
    for k in 0..30u64 {
        let (x, lost, _) = q.take(now + ms(2000 + 30 * k));
        assert_eq!((x, lost), (Some(k as i32), 0));
    }
    // Small blocks: the newest few ms stay.
    for k in 0..100 {
        q.put(ms(1), k);
    }
    q.take(now + ms(4000));
    assert_eq!(q.take(now + ms(5000)), (Some(95), 94, ms(4)));
}

/// The log is told once as blocks begin to be left out, and once when that has been over for a
/// while.
#[test]
fn blocks_left_out_are_said_once() {
    let now = Instant::now();
    let at = |s| now + Duration::from_secs(s);
    let mut behind = Behind::default();
    assert_eq!(behind.note(0, now, "out", 1), None);
    let said = behind.note(3, now, "out", 2).unwrap();
    assert!(
        said.contains("\"out\"") && said.contains("2 of its threads"),
        "{said}"
    );
    assert_eq!(behind.note(4, at(5), "out", 2), None);
    assert_eq!(behind.note(0, at(14), "out", 2), None);
    let over = behind.note(0, at(15), "out", 2).unwrap();
    assert!(over.contains("7 blocks"), "{over}");
    assert_eq!(behind.note(0, at(99), "out", 2), None);
    assert!(behind.note(1, at(100), "out", 2).is_some(), "again");
}

/// A receiver whose path just opened has much to get: the others have each new block before that,
/// and it gets all of it, in order.
#[test]
fn what_is_kept_waits_for_the_others_new_block() {
    type Log = Arc<Mutex<Vec<(&'static str, i64)>>>;
    let log = Log::default();
    let logs = |who: &'static str| {
        let log = log.clone();
        SoundWay::Test(Box::new(move |m| {
            log.lock_ok().push((who, header(&m).timecode));
            true
        }))
    };
    let joins = Arc::new(receiver(Whereabouts::default(), written().0));
    let mut line = line(vec![joins.clone(), on(logs("there"))]);
    let now = Instant::now();
    for k in 0..30 {
        line.turn(now, Some(&block(k, 480)), 0);
    }
    joins.give(logs("joins"), false).unwrap();
    line.turn(now, Some(&block(30, 480)), 0);
    {
        let log = log.lock_ok();
        assert_eq!(log[30], ("there", 30 * units(480)));
        // (More than came, at least: it catches up.)
        assert!(log.len() >= 33, "{}", log.len());
    }
    while line.turn(now, None, 0).is_some() {}
    let of = |who: &str| -> Vec<i64> {
        let log = log.lock_ok();
        log.iter().filter(|x| x.0 == who).map(|x| x.1).collect()
    };
    assert_eq!(of("joins"), times(0..31, 480));
    assert_eq!(of("there"), times(0..31, 480));
}

/// A block that can't be sent on the multicast stream is one each of its receivers didn't get.
#[test]
fn a_block_the_multicast_stream_does_not_take_is_counted() {
    let side = on(SoundWay::Multicast);
    let mut line = line(vec![side.clone()]);
    line.group = Some(GroupSound {
        sock: UdpSocket::bind("127.0.0.1:0").unwrap(),
        // (No datagram goes to port 0.)
        to: SocketAddr::from(([127, 0, 0, 1], 0)),
        id: 1,
        seq: 0,
        packets: Default::default(),
        group: None,
        sent: Default::default(),
        demand: Arc::new(BoostMutex::new((1, 0))),
        wants: Wants {
            audio: true,
            plain: true,
            ..Default::default()
        },
    });
    line.turn(Instant::now(), Some(&block(0, 480)), 0);
    line.turn(Instant::now(), Some(&block(1, 480)), 0);
    assert_eq!(dropped(&side), 2);
}
